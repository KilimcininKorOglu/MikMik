use super::{iso_at, now_ms, pn, Shared, Stopping};
use crate::runner::api::{Api, ApiError};
use crate::runner::session::Abort;
use crate::runner::start::Log;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{watch, Notify};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

const HOLD_FRESH_MS: f64 = 180_000.0;
pub(in crate::runner) const HOLD_RECHECK_MS: f64 = 30_000.0;
pub(in crate::runner) const HOLD_LOOK_MS: f64 = 2000.0;
pub(in crate::runner) const MAX_HOLD_MS: f64 = 86_400_000.0;
pub(in crate::runner) const RELEASE_RETRY_MS: f64 = 15_000.0;
pub(in crate::runner) const DEFERRED_GRACE_MS: f64 = 60_000.0;
const DEFERRED_REMINDERS_MS: [u64; 3] = [1_800_000, 7_200_000, 28_800_000];
const RELEASE_WAITS_MS: [u64; 3] = [500, 1000, 2000];
const NO_ANSWER: [&str; 7] = ["ECONNRESET", "ECONNREFUSED", "EPIPE", "ERR_SOCKET_CLOSED", "ENETUNREACH", "EHOSTUNREACH", "EAI_AGAIN"];
pub(in crate::runner) const POST_TURN_SETTLE_MS: f64 = 7000.0;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::runner) struct TurnSignal {
    pub state: &'static str,
    pub worker_epoch: String,
    pub act: bool,
}

pub(in crate::runner) fn turn_signal(value: Option<&serde_json::Value>) -> Option<TurnSignal> {
    let object = value?.as_object()?;
    let state = match object.get("state")?.as_str()? {
        "SESSION_TURN_STATE_BUSY" => "busy",
        "SESSION_TURN_STATE_WAITING" => "waiting",
        "SESSION_TURN_STATE_REST" => "rest",
        "SESSION_TURN_STATE_LOST" => "lost",
        _ => return None,
    };
    let epoch = match object.get("worker_epoch") {
        Some(serde_json::Value::String(text)) => text.clone(),
        Some(serde_json::Value::Number(n)) => n.to_string(),
        _ => String::new(),
    };
    let worker_epoch = if !epoch.is_empty() && epoch.bytes().all(|b| b.is_ascii_digit()) { epoch } else { "0".into() };
    Some(TurnSignal { state, worker_epoch, act: object.get("act") == Some(&serde_json::Value::Bool(true)) })
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(in crate::runner) enum Kind {
    Startup,
    InitObserved,
    Activity,
    TurnEnd,
    TurnEndDeferred,
    AwaitingAction,
}

impl Kind {
    fn word(self) -> &'static str {
        match self {
            Kind::Startup => "startup",
            Kind::InitObserved => "init-observed",
            Kind::Activity => "activity",
            Kind::TurnEnd => "turn-end",
            Kind::TurnEndDeferred => "turn-end-deferred",
            Kind::AwaitingAction => "awaiting-action",
        }
    }
}

#[derive(Clone, Default, Debug)]
pub(in crate::runner) struct Detail {
    pub child_silent: bool,
    pub child_alive: bool,
    pub prompt_parked: bool,
    pub goes_on_unasked: bool,
    pub live_tasks: usize,
    pub live_task_ids: Vec<String>,
    pub wakeup_in_ms: Option<f64>,
}

impl Detail {
    fn holding(&self) -> Vec<String> {
        let shown = self.live_task_ids.iter().take(5).cloned().collect::<Vec<_>>().join(",");
        let mut parts = Vec::new();
        if self.live_tasks > 0 {
            parts.push(format!("{} background task(s) live [{shown}{}]", self.live_tasks, if self.live_tasks > 5 { ",\u{2026}" } else { "" }));
        }
        if let Some(ms) = self.wakeup_in_ms {
            parts.push(format!("wakeup pending in {}", pn(ms, false, false)));
        }
        parts
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(in crate::runner) enum Why {
    Retire,
    Shutdown,
    MaxAge,
}

impl Why {
    fn word(self) -> &'static str {
        match self {
            Why::Retire => "retire",
            Why::Shutdown => "shutdown",
            Why::MaxAge => "max-age",
        }
    }

    fn passed(self) -> &'static str {
        match self {
            Why::Shutdown => "defer ceiling passed",
            Why::MaxAge => "max session age reached",
            Why::Retire => "retire time passed",
        }
    }

    fn during(self) -> &'static str {
        match self {
            Why::Shutdown => "while shutting down",
            Why::MaxAge => "while at max session age",
            Why::Retire => "while retiring",
        }
    }

    fn grace(self) -> &'static str {
        match self {
            Why::Shutdown => "shutdown grace",
            Why::MaxAge => "max-session-age grace",
            Why::Retire => "retire grace",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(in crate::runner) enum Init {
    Over,
    Starting,
    ReadyIdle,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(in crate::runner) enum Decision {
    Kill,
    Release,
    Wait,
}

#[derive(Clone, Debug)]
pub(in crate::runner) struct Settings {
    pub idle_ms: f64,
    pub startup_ms: f64,
    pub hold_file: Option<String>,
    pub max_hold_ms: f64,
    pub hold_recheck_ms: f64,
    pub hold_look_ms: f64,
    pub retry_ms: f64,
    pub deferred_grace_ms: f64,
}

#[derive(Debug, PartialEq)]
enum Look {
    Fresh,
    Stale,
    TimedOut,
    Failed(String),
}

struct State {
    timer: Option<JoinHandle<()>>,
    restarts_logged: bool,
    idle_since: Option<f64>,
    look: Option<u64>,
    looks: u64,
    held: bool,
    held_again: bool,
    over: bool,
    in_turn: bool,
    deferred: bool,
    phase: Option<Kind>,
    init: Init,
    ready_release: bool,
    deadline: f64,
    generation: u64,
    requested: Option<Why>,
    attempts: u32,
    rpc_failures: u32,
    grace: Option<JoinHandle<()>>,
    reminder: Option<JoinHandle<()>>,
    terminating: bool,
    bg_tasks: usize,
    settling: bool,
    turn_state: Option<TurnSignal>,
}

pub(in crate::runner) struct Clock {
    id: String,
    log: Log,
    settings: Arc<Settings>,
    shared: Arc<Mutex<Shared>>,
    api: Arc<Api>,
    token: Arc<Mutex<String>>,
    abort: Arc<Abort>,
    wake: Arc<Notify>,
    drain_wake: Arc<Notify>,
    health: Option<Arc<crate::runner::health::Health>>,
    done: watch::Receiver<bool>,
    release_stop: CancellationToken,
    state: Mutex<State>,
}

fn clear(handle: &mut Option<JoinHandle<()>>) {
    if let Some(handle) = handle.take() {
        handle.abort();
    }
}

impl Clock {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn new(
        id: &str,
        log: Log,
        settings: Arc<Settings>,
        shared: Arc<Mutex<Shared>>,
        api: Arc<Api>,
        token: Arc<Mutex<String>>,
        abort: Arc<Abort>,
        wake: Arc<Notify>,
        drain_wake: Arc<Notify>,
        health: Option<Arc<crate::runner::health::Health>>,
        done: watch::Receiver<bool>,
        release_stop: CancellationToken,
    ) -> Arc<Clock> {
        let idle_since = shared.lock().unwrap().idle_since.get(id).copied();
        Arc::new(Clock {
            id: id.to_string(),
            log,
            settings,
            shared,
            api,
            token,
            abort,
            wake,
            drain_wake,
            health,
            done,
            release_stop,
            state: Mutex::new(State {
                timer: None,
                restarts_logged: false,
                idle_since,
                look: None,
                looks: 0,
                held: false,
                held_again: false,
                over: false,
                in_turn: false,
                deferred: false,
                phase: None,
                init: Init::Over,
                ready_release: false,
                deadline: 0.0,
                generation: 0,
                requested: None,
                attempts: 0,
                rpc_failures: 0,
                grace: None,
                reminder: None,
                terminating: false,
                bg_tasks: 0,
                settling: false,
                turn_state: None,
            }),
        })
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|error| error.into_inner())
    }

    fn ending(&self, state: &State) -> bool {
        state.over || self.abort.aborted() || state.terminating
    }

    fn releasing(&self) -> bool {
        self.shared.lock().unwrap().releasing.contains(&self.id)
    }

    fn line(&self, text: &str) {
        self.log.line(&format!("[runner:session] {} {text}", self.id));
    }

    fn debug(&self, text: &str) {
        self.log.debug(&format!("[runner:session] {} {text}", self.id));
    }

    fn set_in_turn(&self, state: &mut State, in_turn: bool) {
        state.in_turn = in_turn;
        if let Some(live) = self.shared.lock().unwrap().live.get_mut(&self.id) {
            live.in_turn = in_turn;
        }
        self.drain_wake.notify_one();
    }

    pub(in crate::runner) fn in_turn(&self) -> bool {
        self.state().in_turn
    }

    pub(in crate::runner) fn idle(&self) -> bool {
        let state = self.state();
        matches!(state.phase, Some(Kind::TurnEnd | Kind::AwaitingAction))
    }

    pub(in crate::runner) fn set_bg_tasks(&self, count: usize) {
        self.state().bg_tasks = count;
        if let Some(live) = self.shared.lock().unwrap().live.get_mut(&self.id) {
            live.bg_tasks = count;
        }
        self.drain_wake.notify_one();
    }

    pub(in crate::runner) fn event(self: &Arc<Self>, kind: Kind, detail: Option<Detail>) {
        let detail_ref = detail.clone().unwrap_or_default();
        let silent = kind == Kind::Startup && detail_ref.child_silent;
        let releasing = self.releasing();
        let mut state = self.state();
        if kind == Kind::Startup && detail_ref.child_alive && state.phase != Some(Kind::Startup) {
            drop(state);
            self.debug("ignoring child output as a startup-clock restart: the startup phase is over");
            return;
        }
        if silent && releasing {
            drop(state);
            self.debug(&format!("no child output for {}, but a release is already in flight: leaving it to that one", pn(self.settings.startup_ms, false, false)));
            return;
        }
        clear(&mut state.timer);
        state.generation += 1;
        state.look = None;
        if !state.over {
            if let Some(health) = &self.health {
                let idle = kind == Kind::TurnEnd || (kind == Kind::AwaitingAction && !state.deferred);
                health.session_idle(&self.id, idle);
            }
        }
        match kind {
            Kind::InitObserved => {
                let again = state.requested.and(state.phase);
                drop(state);
                if let Some(phase) = again {
                    self.event(phase, None);
                }
                return;
            }
            Kind::Activity => {
                if state.phase != Some(Kind::Startup) {
                    state.idle_since = None;
                    self.shared.lock().unwrap().idle_since.remove(&self.id);
                    state.held = false;
                    state.held_again = false;
                }
                self.set_in_turn(&mut state, true);
                state.deferred = false;
                state.phase = None;
                state.attempts = 0;
                clear(&mut state.reminder);
                clear(&mut state.grace);
                return;
            }
            Kind::TurnEndDeferred => {
                self.set_in_turn(&mut state, false);
                state.deferred = true;
                state.phase = None;
                clear(&mut state.reminder);
                if self.ending(&state) {
                    return;
                }
                if self.settings.idle_ms > 0.0 {
                    self.remind(&mut state, detail_ref, 0);
                }
                if state.requested.is_some() {
                    drop(state);
                    self.release_after_background();
                }
                return;
            }
            Kind::AwaitingAction if state.deferred => {
                state.phase = None;
                return;
            }
            _ => {}
        }
        clear(&mut state.reminder);
        clear(&mut state.grace);
        self.set_in_turn(&mut state, false);
        state.deferred = false;
        state.phase = Some(kind);
        if self.ending(&state) {
            return;
        }
        let settings = &self.settings;
        let delay = if silent {
            0.0
        } else if state.requested.is_some() {
            if state.attempts == 0 {
                0.0
            } else {
                settings.retry_ms
            }
        } else if kind == Kind::Startup {
            if state.ready_release {
                settings.idle_ms
            } else {
                settings.startup_ms
            }
        } else {
            settings.idle_ms
        };
        if state.requested.is_none() && !silent && delay <= 0.0 {
            if kind != Kind::Startup {
                state.idle_since = None;
                self.shared.lock().unwrap().idle_since.remove(&self.id);
                state.held = false;
                state.held_again = false;
            }
            return;
        }
        if kind == Kind::AwaitingAction {
            let holding = detail_ref.holding();
            if !holding.is_empty() {
                self.line(&format!("awaiting user action overrides deferral ({}) \u{2014} idle clock armed", holding.join(" / ")));
            }
        }
        state.deadline = now_ms() + delay;
        if state.requested.is_none() && !silent {
            let restarted = kind == Kind::Startup && detail_ref.child_alive;
            let why = if restarted {
                "startup, restarted by child output"
            } else if kind == Kind::Startup && state.ready_release {
                "ready and idle"
            } else {
                kind.word()
            };
            let armed = format!(
                "[runner:session] {} idle clock armed ({why}): releases in {} at {} unless new activity arrives",
                self.id,
                pn(delay, true, false),
                iso_at(state.deadline)
            );
            if !restarted {
                self.log.line(&armed);
            } else if state.restarts_logged {
                self.log.debug(&armed);
            } else {
                state.restarts_logged = true;
                self.log.line(&format!("{armed} (later restarts are logged at debug)"));
            }
        }
        if let Some(why) = state.requested.filter(|_| state.attempts == 0 && state.settling) {
            drop(state);
            self.line(&format!(
                "{} \u{2014} release held until the finished turn has been reported to the server (at most SELF_HOSTED_RUNNER_POST_TURN_SETTLE_MS, default {}s)",
                why.passed(),
                POST_TURN_SETTLE_MS / 1000.0
            ));
            return;
        }
        if state.requested.is_none() && kind != Kind::Startup {
            let since = *state.idle_since.get_or_insert_with(now_ms);
            self.shared.lock().unwrap().idle_since.insert(self.id.clone(), since);
        }
        self.arm(&mut state, delay, kind, delay, false);
    }

    fn arm(self: &Arc<Self>, state: &mut State, ms: f64, kind: Kind, limit: f64, checked: bool) {
        let clock = self.clone();
        let generation = state.generation;
        state.timer = Some(tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(ms.max(0.0) as u64)).await;
            clock.fire(generation, kind, limit, checked);
        }));
    }

    fn ran_out(&self, state: &State, kind: Kind, limit: f64) -> String {
        if let Some(why) = state.requested {
            return why.passed().into();
        }
        match kind {
            Kind::Startup if state.init == Init::ReadyIdle => {
                format!("ready and idle with nothing to run, no input for {}", pn(if state.ready_release { self.settings.idle_ms } else { self.settings.startup_ms }, false, false))
            }
            Kind::Startup => format!("no child output for {}", pn(self.settings.startup_ms, false, false)),
            Kind::AwaitingAction => format!("awaiting user action {}", pn(limit, false, false)),
            _ => format!("user idle {}", pn(limit, false, false)),
        }
    }

    fn retry_words(&self, state: &State, limit: f64) -> String {
        match state.requested {
            Some(_) if state.attempts == 0 => "now".into(),
            Some(_) => format!("in {}", pn(self.settings.retry_ms, false, false)),
            None => format!("in {}", pn(limit, false, false)),
        }
    }

    fn fire(self: &Arc<Self>, generation: u64, kind: Kind, limit: f64, checked: bool) {
        let releasing = self.releasing();
        let mut state = self.state();
        if state.generation != generation {
            return;
        }
        state.timer = None;
        if self.ending(&state) || releasing {
            return;
        }
        if state.in_turn {
            drop(state);
            self.line("idle timer fired mid-turn \u{2014} skipping release (stdout-tee likely broken)");
            return;
        }
        if let (false, Some(file), true, None, true, Some(since)) =
            (checked, self.settings.hold_file.clone(), self.settings.max_hold_ms > 0.0, state.requested, kind != Kind::Startup, state.idle_since)
        {
            let until = since + self.settings.max_hold_ms;
            if now_ms() < until {
                state.looks += 1;
                let token = state.looks;
                state.look = Some(token);
                let clock = self.clone();
                let limit_ms = self.settings.hold_look_ms;
                tokio::spawn(async move {
                    let path = file.clone();
                    let looked_at = now_ms();
                    let found = match tokio::time::timeout(Duration::from_millis(limit_ms as u64), tokio::task::spawn_blocking(move || look_at(&path, looked_at))).await {
                        Err(_) => Look::TimedOut,
                        Ok(Err(error)) => Look::Failed(error.to_string()),
                        Ok(Ok(Ok(true))) => Look::Fresh,
                        Ok(Ok(Ok(false))) => Look::Stale,
                        Ok(Ok(Err(why))) => Look::Failed(why),
                    };
                    clock.looked(token, generation, found, &file, until, kind, limit);
                });
                return;
            }
            if state.held {
                state.held = false;
                drop(state);
                self.line(&format!("idle release no longer held: {} have passed since the session went idle (--max-hold-min)", pn(self.settings.max_hold_ms, true, false)));
                state = self.state();
            }
        }
        if state.requested.is_some() {
            state.attempts += 1;
        }
        let ran_out = self.ran_out(&state, kind, limit);
        drop(state);
        self.line(&format!("{ran_out} \u{2014} releasing"));
        self.shared.lock().unwrap().releasing.insert(self.id.clone());
        if kind != Kind::AwaitingAction {
            self.release_after_session();
            self.abort.abort(Some("idle-release"));
            return;
        }
        self.release_now(kind, limit);
    }

    #[allow(clippy::too_many_arguments)]
    fn looked(self: &Arc<Self>, token: u64, generation: u64, found: Look, file: &str, until: f64, kind: Kind, limit: f64) {
        let mut state = self.state();
        if state.look != Some(token) || state.generation != generation || state.timer.is_some() || self.ending(&state) || state.in_turn || state.deferred || state.requested.is_some() {
            return;
        }
        state.look = None;
        let wait = (until - now_ms()).min(self.settings.hold_recheck_ms).max(0.0);
        if found == Look::Fresh {
            state.held_again = false;
            if !state.held {
                state.held = true;
                self.line(&format!(
                    "idle release held: {file} says a process the session left running still lives \u{2014} looking again every {}, until {} at most (--max-hold-min)",
                    pn(self.settings.hold_recheck_ms, true, false),
                    iso_at(until)
                ));
            }
            self.arm(&mut state, wait, kind, limit, false);
            return;
        }
        let said = match &found {
            Look::TimedOut => format!("looking at {file} took longer than {}", pn(self.settings.hold_look_ms, true, false)),
            Look::Failed(why) => format!("the look at {file} failed ({why})"),
            _ => format!("{file} is gone, not a regular file, or has not changed in {}", pn(HOLD_FRESH_MS, true, false)),
        };
        if state.held && !state.held_again {
            state.held_again = true;
            self.line(&format!("idle release still held: {said} \u{2014} looking once more before releasing"));
            self.arm(&mut state, wait, kind, limit, false);
            return;
        }
        if state.held {
            self.line(&format!("idle release no longer held: {said}"));
        } else if found != Look::Stale {
            self.line(&format!("idle release not held: {said} \u{2014} releasing"));
        }
        state.held = false;
        state.held_again = false;
        let generation = state.generation;
        drop(state);
        self.fire(generation, kind, limit, true);
    }

    fn release_after_session(self: &Arc<Self>) {
        let clock = self.clone();
        let mut done = self.done.clone();
        let task = tokio::spawn(async move {
            let _ = done.wait_for(|over| *over).await;
            let answer = clock.release_retrying().await;
            let requested = clock.state().requested;
            let id = clock.id.clone();
            let mut guard = clock.shared.lock().unwrap();
            let shared = &mut *guard;
            shared.settling.remove(&id);
            shared.releasing.remove(&id);
            shared.idle_since.remove(&id);
            let stopping = shared.stopping;
            let ceiling_passed = shared.ceiling_passed;
            if stopping.is_some() {
                clock.wake.notify_one();
            }
            match answer {
                Ok(true) => {
                    drop(guard);
                    clock.line("released after post-session hook \u{2014} parked server-side");
                }
                Ok(false) if stopping == Some(Stopping::Shutdown) => {
                    if !ceiling_passed {
                        shared.respawn.insert(id.clone());
                    }
                    drop(guard);
                    clock.line(if !ceiling_passed {
                        "released=false after post-session hook (pending user event) while shutting down \u{2014} the next poll re-spawns it to serve that event (its idle limit, if it has one, starts over; otherwise it stays until the ceiling)"
                    } else {
                        "released=false after post-session hook (pending user event) after the defer ceiling \u{2014} not re-spawned; it is requeued, snapshot complete, when this runner exits"
                    });
                }
                Ok(false) => {
                    drop(guard);
                    if stopping.is_some() {
                        clock.line("released=false after post-session hook (pending user event) while retiring \u{2014} not re-spawned; it is requeued, snapshot complete, when this runner exits");
                    } else {
                        clock.line(&format!(
                            "released=false after post-session hook (pending user event){} \u{2014} respawns on the next poll, or is requeued by this runner's exit if it is draining (grace=0) or retiring",
                            if requested == Some(Why::MaxAge) { " at max session age" } else { "" }
                        ));
                    }
                }
                Err(error) => {
                    shared.release_failed.insert(id.clone());
                    if stopping == Some(Stopping::Shutdown) && !ceiling_passed {
                        shared.respawn.insert(id.clone());
                    }
                    drop(guard);
                    clock.line(&format!(
                        "ordered release failed after the post-session hook: {} \u{2014} keeping session; respawns on the next poll, or is requeued by this runner's exit if it is draining (grace=0) or retiring",
                        error.message
                    ));
                }
            }
        });
        self.shared.lock().unwrap().settling.insert(self.id.clone(), task);
    }

    async fn release_call(&self, parked: bool) -> Result<bool, ApiError> {
        let token = self.token.lock().unwrap().clone();
        let answer = self.api.release_session(&token, &self.id).await;
        if let Some(health) = &self.health {
            health.released(&self.id, answer.as_ref().ok().copied(), parked);
        }
        answer
    }

    async fn release_retrying(&self) -> Result<bool, ApiError> {
        let tries = RELEASE_WAITS_MS.len() + 1;
        for (index, wait) in RELEASE_WAITS_MS.iter().enumerate() {
            match self.release_call(false).await {
                Ok(released) => return Ok(released),
                Err(error) => {
                    let code = error.transport_code.filter(|code| error.status.is_none() && NO_ANSWER.contains(code));
                    let Some(code) = code.filter(|_| !self.release_stop.is_cancelled()) else { return Err(error) };
                    self.line(&format!("ReleaseSession got no answer ({code}) on try {} of {tries}; trying again in {wait} ms", index + 1));
                    tokio::select! {
                        _ = tokio::time::sleep(Duration::from_millis(*wait)) => {}
                        _ = self.release_stop.cancelled() => return Err(error),
                    }
                }
            }
        }
        self.release_call(false).await
    }

    fn release_now(self: &Arc<Self>, kind: Kind, limit: f64) {
        let clock = self.clone();
        tokio::spawn(async move {
            let answer = clock.release_call(kind == Kind::AwaitingAction).await;
            let mut state = clock.state();
            match answer {
                Ok(released) => {
                    state.rpc_failures = 0;
                    if state.over || clock.abort.aborted() {
                        return;
                    }
                    if released {
                        drop(state);
                        clock.line("released \u{2014} aborting child");
                        clock.abort.abort(Some("idle-release"));
                        return;
                    }
                    clock.shared.lock().unwrap().releasing.remove(&clock.id);
                    let (said, then) = match state.requested {
                        Some(why) => (format!("release declined (queued event behind the parked prompt) {}", why.during()), format!("retrying {}", clock.retry_words(&state, limit))),
                        None => ("released=false while parked at prompt (queued event behind prompt)".to_string(), "re-arming".to_string()),
                    };
                    drop(state);
                    clock.keep(&said, &then, kind);
                }
                Err(error) => {
                    clock.shared.lock().unwrap().releasing.remove(&clock.id);
                    state.rpc_failures += 1;
                    let failures = state.rpc_failures;
                    let then = format!("retrying {}", clock.retry_words(&state, limit));
                    drop(state);
                    let said = format!("releaseSession failed: {}{}", error.message, if failures > 1 { format!(" ({failures} failures in a row)") } else { String::new() });
                    clock.keep(&said, &then, kind);
                }
            }
        });
    }

    fn keep(self: &Arc<Self>, said: &str, then: &str, kind: Kind) {
        let state = self.state();
        let ending = self.ending(&state);
        let again = !ending && !state.in_turn && !state.deferred;
        let phase = state.phase.unwrap_or(kind);
        drop(state);
        self.line(&format!(
            "{said} \u{2014} {}",
            if ending {
                "not retried, the session is ending on this runner".to_string()
            } else if again {
                format!("keeping session, {then}")
            } else {
                "keeping session".to_string()
            }
        ));
        if again {
            self.event(phase, None);
        }
    }

    fn remind(self: &Arc<Self>, state: &mut State, detail: Detail, step: usize) {
        let holding = detail.holding();
        let holding = if holding.is_empty() { "planned resumption".to_string() } else { holding.join(" / ") };
        self.line(&format!("turn ended with {holding} \u{2014} idle clock{} deferred", if step > 0 { " still" } else { "" }));
        if let Some(wait) = DEFERRED_REMINDERS_MS.get(step) {
            let clock = self.clone();
            let wait = *wait;
            state.reminder = Some(tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(wait)).await;
                let mut state = clock.state();
                clock.remind(&mut state, detail, step + 1);
            }));
        }
    }

    fn release_after_background(self: &Arc<Self>) {
        let mut state = self.state();
        if self.ending(&state) || !state.deferred {
            return;
        }
        let Some(why) = state.requested else { return };
        let live = state.bg_tasks;
        if live == 0 {
            state.deferred = false;
            clear(&mut state.grace);
            drop(state);
            self.line(&format!("{} with only perpetual monitor task(s) / a scheduled wakeup holding the turn \u{2014} releasing now", why.passed()));
            self.event(Kind::TurnEnd, None);
            return;
        }
        if state.grace.is_some() {
            return;
        }
        let grace = self.settings.deferred_grace_ms;
        self.line(&format!("{} with {live} background task(s) live \u{2014} allowing {} to finish before releasing", why.passed(), pn(grace, false, false)));
        let clock = self.clone();
        state.grace = Some(tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(grace as u64)).await;
            let mut state = clock.state();
            state.grace = None;
            if clock.ending(&state) || !state.deferred {
                return;
            }
            let live = state.bg_tasks;
            state.deferred = false;
            drop(state);
            clock.line(&if live == 0 {
                format!("background work finished during the {}; only perpetual monitor task(s) / a scheduled wakeup still hold the turn \u{2014} releasing now", why.grace())
            } else {
                format!("{live} background task(s) still live after the {} \u{2014} releasing anyway (a parked session beats a lost worker)", why.grace())
            });
            clock.event(Kind::TurnEnd, None);
        }));
    }

    pub(in crate::runner) fn request(self: &Arc<Self>, why: Why) {
        let mut state = self.state();
        if state.over || self.abort.aborted() {
            return;
        }
        if state.terminating {
            drop(state);
            self.debug(&format!("{} release request while the child is being terminated \u{2014} ignored", why.word()));
            return;
        }
        if let Some(standing) = state.requested {
            drop(state);
            self.debug(&format!("{} release request adds nothing to the standing {} request \u{2014} ignored", why.word(), standing.word()));
            return;
        }
        state.requested = Some(why);
        let Some(phase) = state.phase else {
            if state.deferred && !state.in_turn {
                drop(state);
                self.release_after_background();
                return;
            }
            let when = if state.in_turn {
                "mid-turn \u{2014} releasing as soon as the current turn finishes"
            } else {
                "before the child reported an idle state \u{2014} releasing on its first idle transition"
            };
            drop(state);
            self.line(&format!("{} {when}", why.passed()));
            return;
        };
        drop(state);
        self.line(&format!("{} while idle \u{2014} releasing now", why.passed()));
        self.event(phase, None);
    }

    pub(in crate::runner) fn max_lifetime(self: &Arc<Self>) -> Decision {
        let state = self.state();
        if state.over || self.abort.aborted() {
            return Decision::Kill;
        }
        let decision = if state.phase.is_some() || (state.deferred && !state.in_turn) { Decision::Release } else { Decision::Wait };
        drop(state);
        self.request(Why::MaxAge);
        decision
    }

    pub(in crate::runner) fn terminating(&self) {
        let mut state = self.state();
        if state.terminating {
            return;
        }
        state.terminating = true;
        let armed = state.timer.is_some() || state.grace.is_some();
        clear(&mut state.timer);
        clear(&mut state.grace);
        let requested = state.requested.is_some();
        drop(state);
        if armed || requested {
            self.debug("child is being terminated \u{2014} release clock stood down");
        }
    }

    pub(in crate::runner) fn init_phase(&self, init: Init) {
        let mut state = self.state();
        self.set_init(&mut state, init);
    }

    fn set_init(&self, state: &mut State, init: Init) {
        if let Some(health) = &self.health {
            let delta = i64::from(init == Init::ReadyIdle) - i64::from(state.init == Init::ReadyIdle);
            if delta != 0 {
                health.ready_idle_change(delta);
            }
        }
        state.init = init;
    }

    fn ready_release_applies(&self, state: &State) -> bool {
        let settings = &self.settings;
        settings.idle_ms > 0.0 && settings.hold_file.is_none() && (settings.startup_ms <= 0.0 || (state.timer.is_some() && now_ms() + settings.idle_ms < state.deadline))
    }

    pub(in crate::runner) fn ready_idle(self: &Arc<Self>, ready: bool, reopened: bool) {
        let mut state = self.state();
        let next = if ready { Init::ReadyIdle } else { Init::Starting };
        if state.init == Init::Over || state.init == next || self.ending(&state) {
            return;
        }
        self.set_init(&mut state, next);
        if state.phase != Some(Kind::Startup) {
            return;
        }
        let before = state.ready_release;
        state.ready_release = ready && reopened && self.ready_release_applies(&state);
        if state.ready_release != before {
            drop(state);
            self.event(Kind::Startup, None);
            state = self.state();
        }
        let line = if ready {
            let tail = if state.timer.is_none() {
                String::new()
            } else {
                format!(
                    "; {}: releases at {} unless input arrives",
                    if state.ready_release { "--release-idle-session-min applies" } else { "--startup-timeout-min still applies" },
                    iso_at(state.deadline)
                )
            };
            format!("child is ready and idle with nothing to run{tail}")
        } else {
            "child is no longer idle: it started work or wrote a message".to_string()
        };
        drop(state);
        self.line(&line);
    }

    pub(in crate::runner) fn ended(&self) {
        let mut state = self.state();
        state.over = true;
        clear(&mut state.timer);
        clear(&mut state.grace);
        clear(&mut state.reminder);
        if state.init == Init::ReadyIdle {
            self.set_init(&mut state, Init::Over);
        }
    }

    pub(in crate::runner) fn requested(&self) -> bool {
        self.state().requested.is_some()
    }

    pub(in crate::runner) fn post_turn_settle(self: &Arc<Self>, settling: bool, exited: bool) {
        let mut state = self.state();
        state.settling = settling;
        if let Some(live) = self.shared.lock().unwrap().live.get_mut(&self.id) {
            live.settling = settling;
        }
        self.drain_wake.notify_one();
        let again = (!settling && !exited && state.requested.is_some() && state.attempts == 0).then_some(state.phase).flatten();
        drop(state);
        if let Some(phase) = again {
            self.event(phase, None);
        }
    }

    pub(in crate::runner) fn turn_signal(&self, signal: Option<TurnSignal>) {
        let mut state = self.state();
        if state.over {
            return;
        }
        match signal {
            None => {
                state.turn_state = None;
                if let Some(health) = &self.health {
                    health.turn_state(&self.id, None);
                }
            }
            Some(signal) if state.turn_state.as_ref() != Some(&signal) => {
                if let Some(health) = &self.health {
                    health.turn_state(&self.id, Some(signal.state));
                }
                let line = format!(
                    "turn state from the server: {} (worker epoch {}, {})",
                    signal.state,
                    signal.worker_epoch,
                    if signal.act { "acting on it" } else { "report only" }
                );
                state.turn_state = Some(signal);
                drop(state);
                self.line(&line);
            }
            Some(_) => {}
        }
    }
}

fn reaches_network(path: &str) -> Result<(), String> {
    use crate::bash_guards::worktree::paths as p;
    let network = |text: &str| {
        p::network_share(text) || p::automount(text) || p::volfs(text) || {
            let lowered = text.to_lowercase();
            lowered == "/net" || lowered.starts_with("/network/") || lowered == "/network"
        }
    };
    if !path.starts_with('/') {
        return Err("the path could not be checked for links to a network location: a folder or link on the way could not be read".into());
    }
    let leads = "the path, or a link on the way to it, leads to a network location; point --hold-idle-file at a local file".to_string();
    if network(path) {
        return Err(leads);
    }
    let mut resolved = std::path::PathBuf::from("/");
    let mut rest: std::collections::VecDeque<String> = path.split('/').filter(|part| !part.is_empty() && *part != ".").map(str::to_string).collect();
    let mut hops = 0;
    while let Some(part) = rest.pop_front() {
        if part == ".." {
            resolved.pop();
            continue;
        }
        let next = resolved.join(&part);
        if network(&next.to_string_lossy()) {
            return Err(leads);
        }
        let meta = match std::fs::symlink_metadata(&next) {
            Ok(meta) => meta,
            Err(_) => return Ok(()),
        };
        if !meta.file_type().is_symlink() {
            resolved = next;
            continue;
        }
        hops += 1;
        if hops > 40 {
            return Err("the path could not be checked for links to a network location: a folder or link on the way could not be read".into());
        }
        let target = std::fs::read_link(&next).map_err(|_| "the path could not be checked for links to a network location: a folder or link on the way could not be read".to_string())?;
        let target_text = target.to_string_lossy().into_owned();
        if network(&target_text) {
            return Err(leads);
        }
        let mut parts: std::collections::VecDeque<String> = target_text.split('/').filter(|part| !part.is_empty() && *part != ".").map(str::to_string).collect();
        if target.is_absolute() {
            resolved = std::path::PathBuf::from("/");
        }
        parts.extend(rest.drain(..));
        rest = parts;
    }
    Ok(())
}

fn look_at(path: &str, now: f64) -> Result<bool, String> {
    reaches_network(path)?;
    let meta = match std::fs::metadata(path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound || crate::platform::errno(&error) == Some(libc::ENOTDIR) => return Ok(false),
        Err(error) => return Err(error.to_string()),
    };
    let modified = meta.modified().ok().and_then(|at| at.duration_since(std::time::UNIX_EPOCH).ok()).map_or(f64::NAN, |at| at.as_secs_f64() * 1000.0);
    Ok(meta.is_file() && (now - modified).abs() < HOLD_FRESH_MS)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_hold_file_holds_only_while_it_is_a_fresh_local_file() {
        let dir = std::env::temp_dir().join(format!("claude-runner-hold-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("hold");
        let path = file.to_string_lossy().into_owned();
        assert_eq!(look_at(&path, now_ms()), Ok(false), "absent");
        std::fs::write(&file, "x").unwrap();
        assert_eq!(look_at(&path, now_ms()), Ok(true));
        assert_eq!(look_at(&path, now_ms() + HOLD_FRESH_MS + 1000.0), Ok(false), "older than three minutes");
        assert_eq!(look_at(&dir.to_string_lossy(), now_ms()), Ok(false), "a folder holds nothing");
        assert_eq!(
            look_at("/Network/Servers/host/hold", now_ms()),
            Err("the path, or a link on the way to it, leads to a network location; point --hold-idle-file at a local file".into())
        );
        let link = dir.join("link");
        crate::platform::symlink("/Network/Servers/host/hold", &link).unwrap();
        assert!(look_at(&link.to_string_lossy(), now_ms()).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
