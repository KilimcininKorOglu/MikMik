use crate::runner::start::Log;
use crate::runner::work::clock::{Clock, Detail, Init, Kind};
use serde_json::Value;
use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::mpsc::Receiver;
use tokio_util::sync::CancellationToken;

const WAKEUP_TOOL: &str = "ScheduleWakeup";
const CRON_TOOL: &str = "CronCreate";
const WAKEUP_SLACK_MS: f64 = 120_000.0;
const PERPETUAL_TASKS: [&str; 3] = ["monitor_mcp", "monitor_ws", "repository_download"];

pub(in crate::runner) enum Input {
    Line(String),
    InitMarker,
    TurnBeganMarker,
    Terminating,
}

fn last_stretch(limit: f64) -> f64 {
    if limit <= 0.0 {
        0.0
    } else {
        (limit / 4.0).floor().clamp(1.0, 20_000.0)
    }
}

struct Watchdog {
    limit: f64,
    armed: bool,
    ended: bool,
    deadline: Option<Instant>,
}

impl Watchdog {
    fn arm(&mut self) {
        if !self.armed && !self.ended && self.limit > 0.0 {
            self.armed = true;
        }
        self.heard();
    }

    fn heard(&mut self) {
        if !self.armed || self.ended {
            return;
        }
        let first = (self.limit - 2.0 * last_stretch(self.limit)).max(0.0);
        let total = first + 2.0 * last_stretch(self.limit);
        self.deadline = Some(Instant::now() + Duration::from_millis(total as u64));
    }

    fn end(&mut self) {
        self.ended = true;
        self.armed = false;
        self.deadline = None;
    }
}

pub(in crate::runner) struct Reader {
    pub id: String,
    pub log: Log,
    pub clock: Arc<Clock>,
    pub health: Option<Arc<crate::runner::health::Health>>,
    pub reports_ready_idle: bool,
    pub reopened: bool,
    pub startup_ms: f64,
    pub terminating: Arc<AtomicBool>,
    pub beat_stop: CancellationToken,
    watchdog: Watchdog,
    reported_hook_failures: u16,
    tasks: Vec<(String, String)>,
    teammates: HashSet<String>,
    cron: bool,
    wakeup_at: Option<Instant>,
    wakeup_turn_end: Option<Instant>,
    inited: bool,
    timing: super::InitTiming,
    turn_signal: Option<&'static str>,
    in_turn: bool,
    turn_before_init: bool,
    result_seen: bool,
    waiting: bool,
    waiting_known: bool,
    state_seen: bool,
    parked_before_init: bool,
    turn_starting_seen: bool,
    settle_ms: f64,
    settling: bool,
    settle_until: Option<Instant>,
    settle_at: Option<Instant>,
}

const SETTLE_AFTER_STATE_MS: u64 = 2000;

impl Reader {
    #[allow(clippy::too_many_arguments)]
    pub(in crate::runner) fn new(
        id: &str,
        timing: super::InitTiming,
        log: Log,
        clock: Arc<Clock>,
        health: Option<Arc<crate::runner::health::Health>>,
        reports_ready_idle: bool,
        reopened: bool,
        startup_ms: f64,
        terminating: Arc<AtomicBool>,
        beat_stop: CancellationToken,
        settle_ms: f64,
    ) -> Reader {
        Reader {
            id: id.to_string(),
            log,
            clock,
            health,
            reports_ready_idle,
            reopened,
            startup_ms,
            terminating,
            beat_stop,
            watchdog: Watchdog { limit: startup_ms, armed: false, ended: false, deadline: None },
            reported_hook_failures: 0,
            tasks: Vec::new(),
            teammates: HashSet::new(),
            cron: false,
            wakeup_at: None,
            wakeup_turn_end: None,
            inited: false,
            timing,
            turn_signal: None,
            in_turn: false,
            turn_before_init: false,
            result_seen: false,
            waiting: false,
            waiting_known: false,
            state_seen: false,
            parked_before_init: false,
            turn_starting_seen: false,
            settle_ms,
            settling: false,
            settle_until: None,
            settle_at: None,
        }
    }

    fn tell(&self, kind: Kind, detail: Option<Detail>) {
        if kind != Kind::Activity && self.terminating.load(Ordering::SeqCst) {
            let word = match kind {
                Kind::Startup => "startup",
                Kind::InitObserved => "init-observed",
                Kind::TurnEnd => "turn-end",
                Kind::TurnEndDeferred => "turn-end-deferred",
                Kind::AwaitingAction => "awaiting-action",
                Kind::Activity => "activity",
            };
            self.log.debug(&format!("[runner:session] {} ignoring '{word}' from a child that is being terminated", self.id));
            return;
        }
        self.clock.event(kind, detail);
    }

    fn wakeup_pending(&self) -> bool {
        self.wakeup_at.is_some_and(|at| Instant::now() < at)
    }

    fn detail(&self) -> Detail {
        Detail {
            live_tasks: self.tasks.len(),
            live_task_ids: self.tasks.iter().map(|(id, kind)| format!("{id}:{kind}")).collect(),
            wakeup_in_ms: self.wakeup_at.map(|at| at.saturating_duration_since(Instant::now()).as_millis() as f64),
            ..Detail::default()
        }
    }

    fn tell_tasks(&self) {
        let live = self.tasks.iter().filter(|(_, kind)| !PERPETUAL_TASKS.contains(&kind.as_str())).count();
        self.clock.set_bg_tasks(live);
    }

    fn turn_end(&self) {
        let goes_on = !self.teammates.is_empty() || self.cron;
        if self.waiting || goes_on {
            self.tell(Kind::TurnEnd, Some(Detail { prompt_parked: self.waiting, goes_on_unasked: goes_on, ..self.detail() }));
        } else {
            self.tell(Kind::TurnEnd, None);
        }
    }

    fn turn_end_if_free(&mut self) {
        if self.in_turn || !self.tasks.is_empty() || self.wakeup_pending() {
            return;
        }
        self.wakeup_turn_end = None;
        self.turn_end();
    }

    fn turn_end_deferred(&mut self) {
        self.tell(Kind::TurnEndDeferred, Some(self.detail()));
        self.wakeup_turn_end = self.wakeup_at;
    }

    fn initialized(&mut self) {
        self.inited = true;
        self.log.line(&self.timing.finish(&self.id, None, Instant::now()));
        self.watchdog.end();
        self.beat_stop.cancel();
        if let Some(health) = &self.health {
            health.init_end(&self.id);
            health.init_steps(&self.timing.seconds);
        }
        self.clock.init_phase(Init::Over);
    }

    fn not_ready_idle(&self) {
        if self.reports_ready_idle {
            self.clock.ready_idle(false, false);
        }
    }

    fn turn_began(&mut self, signal: &'static str) {
        if self.inited || (signal == "stderr" && self.turn_signal.is_some()) || crate::env_registry::env_bool("CLAUDE_RUNNER_DISABLE_TURN_BEGAN_BEFORE_INIT") {
            return;
        }
        self.not_ready_idle();
        if self.turn_signal.is_none() {
            self.log.line(&format!(
                "[runner:session] {} a turn started (signal on {}){}",
                self.id,
                if signal == "tee" { "the activity channel" } else { "stderr" },
                if self.startup_ms > 0.0 { ": until the child has initialized, --startup-timeout-min now counts from its last line on the activity channel" } else { "" }
            ));
        }
        if signal == "tee" && self.turn_signal == Some("stderr") {
            self.log.debug(&format!("[runner:session] {} a turn started: signal also read on the activity channel, after stderr (both channels work; no action needed)", self.id));
        }
        self.turn_signal = Some(signal);
        self.watchdog.arm();
        if signal == "stderr" {
            self.tell(Kind::InitObserved, None);
            return;
        }
        self.in_turn = true;
        self.turn_before_init = true;
        self.tell(Kind::Activity, None);
        self.wakeup_at = None;
        self.wakeup_turn_end = None;
    }

    fn settle_in(&mut self, ms: u64) {
        let at = Instant::now() + Duration::from_millis(ms);
        self.settle_at = Some(self.settle_until.map_or(at, |until| until.min(at)));
    }

    fn settle_begin(&mut self) {
        self.settle_until = Some(Instant::now() + Duration::from_millis(self.settle_ms as u64));
        if !self.settling {
            self.settling = true;
            self.clock.post_turn_settle(true, false);
        }
        self.settle_in(self.settle_ms as u64);
    }

    fn settle_end(&mut self, exited: bool) {
        self.settle_at = None;
        if self.settling {
            self.settling = false;
            self.clock.post_turn_settle(false, exited);
        }
    }

    fn line(&mut self, text: &str) {
        let Ok(Value::Object(line)) = serde_json::from_str::<Value>(text) else { return };
        let kind = line.get("type").and_then(Value::as_str);
        if kind.is_some() {
            self.watchdog.heard();
        }
        let kind = kind.unwrap_or_default();
        let subtype = line.get("subtype").and_then(Value::as_str).unwrap_or_default();
        let system = kind == "system";
        let state = line.get("state").and_then(Value::as_str);
        if !self.inited && (kind == "user" || kind == "assistant" || (system && (subtype == "turn_starting" || subtype == "task_started" || (subtype == "session_state_changed" && state != Some("idle"))))) {
            self.not_ready_idle();
        }
        if system && subtype == "hook_no_verdict" {
            let managed = match line.get("tier").and_then(Value::as_str) {
                Some("managed") => true,
                Some("other") => false,
                _ => return,
            };
            let Some(reason) = line.get("reason").and_then(Value::as_str) else { return };
            let Some(index) = crate::runner::health::REASONS.iter().position(|r| *r == reason) else { return };
            let Some(refused) = line.get("callRefused").and_then(Value::as_bool) else { return };
            if let Some(health) = &self.health {
                health.no_verdict(managed, index, refused);
            }
            if !managed { return; }
            let reason = match reason {
                "timed_out" => "it gave no answer in time",
                "could_not_start" => "it could not be started, or exited 126 or 127",
                "exit_status" => "it exited with a status other than 0 or 2, or was killed",
                "bad_answer" => "its answer could not be read",
                "http_status" => "an HTTP status that is not a success came back, from its server or from a proxy on the way",
                "http_no_answer" => "its HTTP request was not sent or got no answer",
                _ => "it failed in another way",
            };
            let bit = 1 << (2 * index + usize::from(refused));
            if self.reported_hook_failures & bit == 0 {
                self.reported_hook_failures |= bit;
                let decision = if refused { "and the call was refused because of that" } else { "so the other hooks and the usual permission check decided" };
                self.log.line(&format!("[runner:warn] {}: one of your organization's PreToolUse hooks failed: {reason}. It gave no decision on a tool call, {decision}. This line never names the hook or the call. Later failures like this one in this session are counted (claude_code_self_hosted_runner_hook_no_verdict_total on /metrics) but not logged.", self.id));
            }
            return;
        }
        if system && subtype == "start_folder" {
            return;
        }
        if kind == "assistant" {
            self.log.debug("[runner:session] Activity: assistant message");
        } else if kind == "result" {
            self.log.debug(&format!("[runner:session] Result: subtype={}", line.get("subtype").map(js_text).unwrap_or_else(|| "undefined".into())));
        }
        let task_id = line.get("task_id").and_then(Value::as_str).map(str::to_string);
        if system && subtype == "task_started" {
            let task_type = line.get("task_type").and_then(Value::as_str);
            if let (Some(id), Some("in_process_teammate")) = (&task_id, task_type) {
                self.teammates.insert(id.clone());
            } else if let Some(id) = task_id {
                self.tasks.retain(|(known, _)| *known != id);
                self.tasks.push((id, task_type.unwrap_or("unknown").to_string()));
                self.tell_tasks();
            }
            return;
        }
        if system && subtype == "task_updated" {
            let status = line.get("patch").and_then(|patch| patch.get("status")).and_then(Value::as_str);
            let ended = task_id.clone().filter(|_| matches!(status, Some("completed" | "failed" | "killed")));
            if let Some(id) = ended {
                self.teammates.remove(&id);
                if self.drop_task(&id) {
                    self.tell_tasks();
                    self.turn_end_if_free();
                }
            }
            return;
        }
        if system && subtype == "task_notification" {
            if let Some(id) = task_id {
                self.teammates.remove(&id);
                if self.drop_task(&id) {
                    self.tell_tasks();
                    self.turn_end_if_free();
                }
            }
            return;
        }
        if system && subtype == "background_tasks_changed" {
            return;
        }
        if system && subtype == "hook_response" && line.get("hook_event").and_then(Value::as_str) == Some("SessionStart") && line.get("outcome").and_then(Value::as_str) == Some("error") {
            if let Some(health) = &self.health {
                health.session_start_hook_error();
            }
            return;
        }
        if system && subtype == "init" {
            if !self.inited {
                self.initialized();
            }
            self.tell(Kind::Activity, None);
            return;
        }
        if system && subtype == "ready_idle" {
            if self.reports_ready_idle {
                self.clock.ready_idle(true, self.reopened);
            }
            return;
        }
        if system && subtype == "turn_began_before_init" {
            self.turn_began("tee");
            return;
        }
        if system && subtype == "turn_starting" {
            if !self.inited {
                return;
            }
            self.turn_starting_seen = true;
            self.tell(Kind::Activity, None);
            return;
        }
        if system && subtype == "session_state_changed" {
            self.state_seen = true;
            if self.settling {
                self.settle_in(SETTLE_AFTER_STATE_MS);
            }
            let waiting = line.get("waiting_on_user").and_then(Value::as_bool);
            if let Some(waiting) = waiting {
                self.waiting_known = true;
                self.waiting = waiting;
            }
            if state == Some("idle") {
                if !self.result_seen || (self.turn_before_init && !self.inited) {
                    self.in_turn = false;
                    self.turn_before_init = false;
                    if self.result_seen && (!self.tasks.is_empty() || self.wakeup_pending()) {
                        self.turn_end_deferred();
                    } else {
                        self.turn_end();
                    }
                }
                return;
            }
            if !self.inited {
                if waiting.unwrap_or(state == Some("requires_action")) {
                    self.parked_before_init = true;
                } else if !self.parked_before_init {
                    return;
                }
            }
            match waiting {
                Some(true) => self.tell(Kind::AwaitingAction, None),
                Some(false) => self.tell(Kind::Activity, None),
                None if state == Some("requires_action") => self.tell(Kind::AwaitingAction, None),
                None if state == Some("running") => self.tell(Kind::Activity, None),
                None => {}
            }
            return;
        }
        if kind == "assistant" {
            if let Some(content) = line.get("message").and_then(|m| m.get("content")).and_then(Value::as_array) {
                for block in content.iter().filter(|block| block.get("type").and_then(Value::as_str) == Some("tool_use")) {
                    match block.get("name").and_then(Value::as_str) {
                        Some(CRON_TOOL) => self.cron = true,
                        Some(WAKEUP_TOOL) => {
                            let delay = block.get("input").and_then(|input| input.get("delaySeconds")).map(js_number).unwrap_or(f64::NAN);
                            if delay.is_finite() {
                                let seconds = delay.clamp(60.0, 3600.0);
                                self.wakeup_at = Some(Instant::now() + Duration::from_millis((seconds * 1000.0 + WAKEUP_SLACK_MS) as u64));
                            }
                        }
                        _ => {}
                    }
                }
            }
        }
        if kind == "result" {
            if let Some(health) = &self.health {
                health.turn_result(&line);
            }
            self.settle_begin();
            self.in_turn = false;
            self.turn_before_init = false;
            self.result_seen = true;
            if self.tasks.is_empty() && !self.wakeup_pending() {
                self.turn_end();
            } else if self.waiting && !crate::env_registry::env_bool("CLAUDE_RUNNER_DISABLE_AWAITING_ACTION_OVERRIDE") {
                self.tell(Kind::AwaitingAction, Some(self.detail()));
            } else {
                self.turn_end_deferred();
            }
        } else if kind == "user" || kind == "assistant" {
            if line.get("from_subagent") == Some(&Value::Bool(true)) {
                return;
            }
            if self.turn_signal.is_none() && !self.inited && !self.state_seen && !self.result_seen {
                self.tell(Kind::Startup, Some(Detail { child_alive: true, ..self.detail() }));
                return;
            }
            if !self.in_turn && kind == "user" {
                self.wakeup_at = None;
            }
            self.in_turn = true;
            self.wakeup_turn_end = None;
            if !self.waiting_known {
                self.tell(Kind::Activity, None);
            }
        }
    }

    fn drop_task(&mut self, id: &str) -> bool {
        let before = self.tasks.len();
        self.tasks.retain(|(known, _)| known != id);
        self.tasks.len() != before
    }

    pub(in crate::runner) async fn run(mut self, mut input: Receiver<Input>) -> bool {
        loop {
            let deadlines = [self.watchdog.deadline, self.wakeup_turn_end, self.settle_at];
            let next = deadlines.iter().flatten().min().copied();
            let received = tokio::select! {
                received = input.recv() => received,
                _ = async { match next { Some(at) => tokio::time::sleep_until(at.into()).await, None => std::future::pending().await } } => {
                    let now = Instant::now();
                    if self.watchdog.deadline.is_some_and(|at| at <= now) {
                        // `onSilent`, after the watchdog armed itself again.
                        self.watchdog.heard();
                        self.tell(Kind::Startup, Some(Detail { child_silent: true, ..self.detail() }));
                    }
                    if self.wakeup_turn_end.is_some_and(|at| at <= now) {
                        self.wakeup_turn_end = None;
                        self.wakeup_at = None;
                        self.turn_end_if_free();
                    }
                    if self.settle_at.is_some_and(|at| at <= now) {
                        self.settle_end(false);
                    }
                    continue;
                }
            };
            match received {
                None => break,
                Some(Input::Line(text)) => self.line(&text),
                Some(Input::InitMarker) => {
                    if !self.inited {
                        self.initialized();
                        self.tell(Kind::InitObserved, None);
                        self.log.debug(&format!("[runner:session] {} sawInit latched via stderr SDKStartup marker", self.id));
                    }
                }
                Some(Input::TurnBeganMarker) => self.turn_began("stderr"),
                Some(Input::Terminating) => self.watchdog.end(),
            }
        }
        self.watchdog.end();
        self.settle_end(true);
        self.inited
    }
}

fn js_text(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Null => "null".into(),
        other => other.to_string(),
    }
}

fn js_number(value: &Value) -> f64 {
    match value {
        Value::Number(n) => n.as_f64().unwrap_or(f64::NAN),
        Value::String(text) => crate::runner::options::js_number(text),
        Value::Bool(flag) => f64::from(u8::from(*flag)),
        Value::Null => 0.0,
        _ => f64::NAN,
    }
}
