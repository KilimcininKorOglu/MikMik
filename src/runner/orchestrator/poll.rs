use super::health::{now_ms, QueueCounts, Shared};
use super::hook::{self, Allowed, Outcome};
use crate::runner::api::{self, Api, ApiError, Nack};
use crate::runner::start::{rand_unit, Log};
use serde_json::{json, Value};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

const RETRY_FIRST_MS: f64 = 1000.0;
const RETRY_MAX_MS: f64 = 30_000.0;
pub(super) const POLL_INTERVAL_MS: f64 = 5000.0;
const JITTER: f64 = 0.2;
const SKEW_WARN_MS: f64 = 60_000.0;
const FATAL: [u16; 5] = [400, 401, 403, 404, 426];

pub(super) struct Settings {
    pub hook_path: String,
    pub hook_concurrency: usize,
    pub hook_timeout_ms: f64,
    pub expected_spawn_seconds: i64,
    pub min_idle: i64,
    pub labels: Vec<(String, Allowed)>,
    pub debug_dir: Option<Arc<hook::DebugFiles>>,
    pub extra_env: Vec<(String, String)>,
    pub kill_grace_ms: f64,
    pub poll_interval_ms: f64,
}

#[derive(Clone)]
pub(super) struct Drain {
    pub stop: CancellationToken,
    pub abort_at: Arc<Mutex<Option<Instant>>>,
}

#[derive(Debug, PartialEq)]
pub(super) enum Ended {
    Stopped,
    Fatal(String),
}

#[derive(Default)]
struct Summary {
    at: Option<Instant>,
    poll_in_flight: bool,
    hooks_running: usize,
    started: usize,
    handed_back: usize,
    standby_dropped: usize,
    hooks_ok: usize,
    hooks_failed: usize,
    hooks_stopped: usize,
    nacks_failed: usize,
}

struct Context {
    api: Arc<Api>,
    secret: String,
    health: Shared,
    log: Log,
    settings: Settings,
    abort: CancellationToken,
    drain: Option<Drain>,
    summary: Mutex<Summary>,
    hooks_running: AtomicUsize,
    poll_in_flight: AtomicBool,
    failed_at: Mutex<Option<Instant>>,
}

impl Context {
    fn stopping(&self) -> &CancellationToken {
        self.drain.as_ref().map_or(&self.abort, |drain| &drain.stop)
    }

    fn draining(&self) -> bool {
        self.drain.is_some() && self.stopping().is_cancelled()
    }

    fn note_stop(&self) {
        if !self.draining() {
            return;
        }
        let mut summary = self.summary.lock().unwrap();
        if summary.at.is_none() {
            summary.at = Some(Instant::now());
            summary.poll_in_flight = self.poll_in_flight.load(Ordering::SeqCst);
            summary.hooks_running = self.hooks_running.load(Ordering::SeqCst);
        }
    }

    fn nack_stop(&self) -> CancellationToken {
        if self.draining() && !self.abort.is_cancelled() {
            CancellationToken::new()
        } else {
            self.abort.clone()
        }
    }

    fn line(&self, text: &str) {
        self.log.line(text);
    }

    fn hook_failed(&self, text: String) {
        *self.failed_at.lock().unwrap() = Some(Instant::now());
        let mut health = self.health.lock().unwrap();
        if health.connected {
            health.last_error = Some(text);
        }
    }

    fn gave_up(&self, cause: &str) {
        self.line(&format!("[runner:warn] Anthropic stopped trying to start a runner for {cause} Once the cause is fixed, a new message can put a session back in the queue, and so can an organization Owner's Retry in the environment's Activity tab (Admin settings → Cloud environments)."));
    }

    async fn nack(&self, nack: Nack, stop: &CancellationToken) -> Result<(), ApiError> {
        let gave_up = self.api.nack_spawn_hint(&self.secret, &nack, stop).await?;
        if gave_up {
            if nack.retryable {
                self.gave_up(&format!("session={}: at least ten tries in a row gave no runner. An earlier line for this session describes the last try.", nack.session_uuid));
            }
            let mut health = self.health.lock().unwrap();
            if nack.retryable {
                health.given_up_retries_exhausted += 1;
            } else {
                health.given_up_hook_declined += 1;
            }
        }
        Ok(())
    }
}

fn shown(text: &str) -> String {
    crate::runner::session::redact(text).chars().filter(|c| !matches!(*c as u32, 0x00..=0x08 | 0x0b..=0x1f | 0x7f)).collect()
}

fn field(hint: &Value, key: &str) -> String {
    match hint.get(key) {
        None => "undefined".into(),
        Some(Value::String(text)) => text.clone(),
        Some(Value::Null) => "null".into(),
        Some(other) => other.to_string(),
    }
}

fn exit_text(code: Option<i32>) -> String {
    code.map_or_else(|| "null".to_string(), |c| c.to_string())
}

async fn pause(ms: f64, stop: &CancellationToken) {
    tokio::select! {
        _ = tokio::time::sleep(Duration::from_millis(ms.max(0.0) as u64)) => {}
        _ = stop.cancelled() => {}
    }
}

async fn serve_hint(context: Arc<Context>, hint: Value, server_date: Option<String>, warm: bool) {
    {
        let mut health = context.health.lock().unwrap();
        health.last_hint_at = now_ms();
        if warm {
            health.warm_hints_dispatched += 1;
        }
    }
    let reason = hook::spawn_reason(hint.get("spawn_reason").and_then(Value::as_str).unwrap_or_default()).unwrap_or("-").to_string();
    let (session, attempt, jti) = (field(&hint, "session_uuid"), field(&hint, "attempt"), field(&hint, "jti"));
    context.hooks_running.fetch_add(1, Ordering::SeqCst);
    let mut refused = None;
    let mut ran = false;
    let outcome = match hook::labels(&context.settings.labels, hint.get("metadata")) {
        Err(refusal) => {
            let outcome = Outcome {
                exit_code: Some(2),
                user_message: Some(refusal.user_message()),
                stderr_tail: format!("spawn-runner hook setup failed: {}", refusal.message()),
                ..Outcome::default()
            };
            refused = Some(refusal);
            outcome
        }
        Ok(labels) => {
            let settings = &context.settings;
            let run = hook::Run {
                hook_path: settings.hook_path.clone(),
                jwt: hint.get("work_order_jwt").and_then(Value::as_str).unwrap_or_default().to_string(),
                claims: hook::claims(&hint, server_date.as_deref()),
                labels,
                timeout_ms: settings.hook_timeout_ms,
                debug_dir: settings.debug_dir.clone(),
                extra_env: settings.extra_env.clone(),
                stop: context.abort.clone(),
                log: context.log.clone(),
                kill_grace_ms: settings.kill_grace_ms,
            };
            match hook::run(run).await {
                Ok(outcome) => {
                    ran = true;
                    outcome
                }
                Err(message) => Outcome { exit_code: Some(1), stderr_tail: format!("spawn-runner hook setup failed: {message}"), ..Outcome::default() },
            }
        }
    };
    context.hooks_running.fetch_sub(1, Ordering::SeqCst);
    context.health.lock().unwrap().hook_took(outcome.duration_ms as f64 / 1000.0);
    context.note_stop();
    let stopped = context.summary.lock().unwrap().at.is_some();
    if outcome.ok {
        {
            let mut health = context.health.lock().unwrap();
            health.hooks_ok += 1;
            health.last_hook_ok_at = now_ms();
            if warm {
                health.last_warm_hook_ok_at = health.last_hook_ok_at;
            }
        }
        context.line(&format!("[runner:orchestrator] ok session={session} attempt={attempt} jti={jti} reason={reason} ({}ms)", outcome.duration_ms));
        if stopped {
            context.summary.lock().unwrap().hooks_ok += 1;
            context.line(&format!("[runner:orchestrator] stop: hook ended ok session={session} attempt={attempt} jti={jti} ({}ms)", outcome.duration_ms));
        }
        return;
    }
    let signalled = !outcome.timed_out && !outcome.exec_error && outcome.exit_code.is_none_or(|code| (129..=159).contains(&code));
    if stopped {
        let mut summary = context.summary.lock().unwrap();
        if signalled {
            summary.hooks_stopped += 1;
        } else {
            summary.hooks_failed += 1;
        }
    }
    let error = shown(&if !outcome.stderr_tail.is_empty() {
        outcome.stderr_tail.clone()
    } else if outcome.exit_code.is_none() {
        "hook killed by external signal (no stderr)".to_string()
    } else {
        format!("exit {}", exit_text(outcome.exit_code))
    });
    let retryable = outcome.exit_code == Some(1) || outcome.timed_out || (outcome.exit_code.is_none() && !outcome.exec_error);
    let failure_kind = if !ran {
        refused.as_ref().map(|_| "SESSION_FAILURE_KIND_SESSION_CONFIG_ERROR")
    } else if outcome.timed_out {
        Some("SESSION_FAILURE_KIND_SPAWN_TIMEOUT")
    } else {
        Some("SESSION_FAILURE_KIND_SPAWN_HOOK_ERROR")
    };
    {
        let mut health = context.health.lock().unwrap();
        if retryable {
            health.hooks_retryable += 1;
        } else {
            health.hooks_non_retryable += 1;
        }
    }
    let how = if !ran {
        "setup failed before it ran".to_string()
    } else if outcome.timed_out {
        "timed out".to_string()
    } else if outcome.exec_error {
        "could not be started".to_string()
    } else if outcome.exit_code.is_none() {
        "killed by a signal".to_string()
    } else {
        format!("exit {}", exit_text(outcome.exit_code))
    };
    context.hook_failed(format!("spawn-runner hook failed: {how}; see the orchestrator's log"));
    if warm {
        context.line(&format!(
            "[runner:orchestrator] warm hook failed jti={jti} exit={} timedOut={}: {error} \u{2014} lease expiry will re-mint",
            exit_text(outcome.exit_code),
            outcome.timed_out
        ));
        return;
    }
    if context.draining() && !context.abort.is_cancelled() && signalled {
        context.summary.lock().unwrap().nacks_failed += 1;
        context.line(&format!(
            "[runner:orchestrator] stop: no nack for session={session} attempt={attempt} jti={jti} exit={}: a signal ended its hook during the shutdown drain, and the hook may already have submitted its runner \u{2014} if it had not, lease expiry will re-admit",
            exit_text(outcome.exit_code)
        ));
        return;
    }
    let user_message = if signalled || outcome.timed_out { None } else { outcome.user_message.clone() };
    if outcome.user_message.is_some() && user_message.is_none() {
        context.line(&format!(
            "[runner:orchestrator] spawn-runner jti={jti}: the user-message line above was not sent to the session's user, because the hook timed out or a signal ended it (an exit status of 129 to 159 counts as one)."
        ));
    }
    context.line(&format!(
        "[runner:orchestrator] nack session={session} attempt={attempt} exit={} timedOut={} retryable={retryable} reason={reason}: {error}",
        exit_text(outcome.exit_code),
        outcome.timed_out
    ));
    let nack = Nack {
        session_uuid: hint.get("session_uuid").and_then(Value::as_str).unwrap_or_default().to_string(),
        attempt: hint.get("attempt").cloned().unwrap_or(json!(0)),
        error,
        retryable,
        failure_kind,
        user_message,
    };
    let stop = context.nack_stop();
    if let Err(failure) = context.nack(nack, &stop).await {
        if stopped {
            context.summary.lock().unwrap().nacks_failed += 1;
        }
        context.line(&format!("[runner:orchestrator] nack failed session={session}: {failure} \u{2014} lease expiry will re-admit"));
    }
}

async fn hand_back(context: Arc<Context>, hint: Value) {
    let (session, attempt, jti) = (field(&hint, "session_uuid"), field(&hint, "attempt"), field(&hint, "jti"));
    context.summary.lock().unwrap().handed_back += 1;
    context.line(&format!(
        "[runner:orchestrator] stop: handing back session={session} attempt={attempt} jti={jti}, which the poll in flight brought: too little of the shutdown drain is left to run its hook"
    ));
    let nack = Nack {
        session_uuid: hint.get("session_uuid").and_then(Value::as_str).unwrap_or_default().to_string(),
        attempt: hint.get("attempt").cloned().unwrap_or(json!(0)),
        error: "orchestrator is shutting down: the spawn-runner hook was not run".into(),
        retryable: true,
        failure_kind: None,
        user_message: None,
    };
    if let Err(failure) = context.nack(nack, &CancellationToken::new()).await {
        context.summary.lock().unwrap().nacks_failed += 1;
        context.line(&format!("[runner:orchestrator] nack failed session={session}: {failure} \u{2014} lease expiry will re-admit"));
    }
}

fn skew(date: Option<&str>) -> Option<f64> {
    let at = chrono::DateTime::parse_from_rfc2822(date?).ok()?;
    Some(now_ms() - at.timestamp_millis() as f64)
}

fn parse_time(text: &str) -> Option<f64> {
    chrono::DateTime::parse_from_rfc3339(text).ok().map(|at| at.timestamp_millis() as f64).or_else(|| chrono::DateTime::parse_from_rfc2822(text).ok().map(|at| at.timestamp_millis() as f64))
}

pub(super) async fn run(api: Arc<Api>, secret: String, health: Shared, log: Log, settings: Settings, abort: CancellationToken, drain: Option<Drain>) -> Ended {
    let context = Arc::new(Context {
        api,
        secret,
        health,
        log,
        settings,
        abort,
        drain,
        summary: Mutex::new(Summary::default()),
        hooks_running: AtomicUsize::new(0),
        poll_in_flight: AtomicBool::new(false),
        failed_at: Mutex::new(None),
    });
    let noted = context.drain.as_ref().map(|drain| {
        let (context, stop) = (context.clone(), drain.stop.clone());
        tokio::spawn(async move {
            stop.cancelled().await;
            context.note_stop();
        })
    });
    let settings = &context.settings;
    let concurrency = settings.hook_concurrency;
    let interval = settings.poll_interval_ms;
    let mut retry = RETRY_FIRST_MS;
    let mut running: JoinSet<()> = JoinSet::new();
    let mut ended = Ended::Stopped;
    while !context.stopping().is_cancelled() && !context.abort.is_cancelled() {
        while running.try_join_next().is_some() {}
        if running.len() >= concurrency {
            let _ = running.join_next().await;
            continue;
        }
        let wanted = concurrency - running.len();
        context.health.lock().unwrap().last_poll_at = now_ms();
        context.poll_in_flight.store(true, Ordering::SeqCst);
        let mut body = json!({
            "orchestrator_uuid": context.health.lock().unwrap().orchestrator_uuid,
            "hostname": context.health.lock().unwrap().hostname,
            "client_version": crate::config::VERSION,
            "max": wanted,
            "expected_spawn_seconds": settings.expected_spawn_seconds,
        });
        if settings.min_idle > 0 {
            body["min_idle"] = json!(settings.min_idle);
        }
        let answer = context.api.poll_spawn_hints(&context.secret, &body, &context.abort).await;
        context.poll_in_flight.store(false, Ordering::SeqCst);
        let answer = match answer {
            Ok(answer) => answer,
            Err(error) => {
                if context.abort.is_cancelled() {
                    break;
                }
                context.health.lock().unwrap().poll_failed(api::failure_class(&error));
                let status = error.status;
                let message = shown(&error.message);
                let http = status.map(|s| format!(" (HTTP {s})")).unwrap_or_default();
                if context.stopping().is_cancelled() {
                    {
                        let mut health = context.health.lock().unwrap();
                        health.connected = false;
                        health.last_error = Some(message.clone());
                    }
                    context.line(&format!(
                        "[runner:orchestrator] stop: the poll in flight failed{http}: {message}. If the server had claimed a session for this poll, that session is requested again only after --expected-spawn-seconds"
                    ));
                    break;
                }
                if let Some(status) = status.filter(|s| FATAL.contains(s)) {
                    {
                        let mut health = context.health.lock().unwrap();
                        health.connected = false;
                        health.last_error = Some(message.clone());
                    }
                    while running.try_join_next().is_some() {}
                    if !running.is_empty() {
                        context.line(&format!("[runner:orchestrator] poll rejected (HTTP {status}): waiting for {} running hook(s) to end, then exiting", running.len()));
                        while running.join_next().await.is_some() {}
                    }
                    ended = Ended::Fatal(if status == 426 {
                        format!("orchestrator version too old (HTTP 426): {message} \u{2014} upgrade and restart")
                    } else {
                        format!("PollSpawnHints rejected (HTTP {status}): {message}")
                    });
                    break;
                }
                {
                    let mut health = context.health.lock().unwrap();
                    health.connected = false;
                    health.last_error = Some(message.clone());
                }
                context.line(&format!("[runner:orchestrator] poll failed{http}: {message} \u{2014} retrying in {}s", (retry / 1000.0).round() as i64));
                pause(retry, context.stopping()).await;
                retry = (retry * 2.0).min(RETRY_MAX_MS);
                continue;
            }
        };
        {
            let failed_long_ago = context.failed_at.lock().unwrap().is_none_or(|at| at.elapsed().as_millis() as f64 >= interval);
            let mut health = context.health.lock().unwrap();
            if !health.connected || failed_long_ago {
                health.last_error = None;
            }
            health.connected = true;
            retry = RETRY_FIRST_MS;
            if let Some(skew) = skew(answer.server_date.as_deref()) {
                health.clock_skew_ms = Some(skew);
                if skew.abs() > SKEW_WARN_MS {
                    context.line(&format!("[runner:warn] clock skew {}s vs server \u{2014} check NTP (work-order exp checks may fail)", (skew / 1000.0).round() as i64));
                }
            }
            health.queue_counts = Some(QueueCounts { pending: answer.pending_count, backing_off: answer.backing_off_count, circuit_broken: answer.circuit_broken_count });
            health.pool_pending_session_count = Some(answer.pool_pending_session_count);
            health.pool_active_session_count = Some(answer.pool_active_session_count);
            health.given_up_lease_expiry += answer.given_up_count.max(0) as u64;
            if answer.given_up_count > 0 {
                context.gave_up(&format!("{} session(s): at least ten tries in a row gave no runner, and on the last none registered within --expected-spawn-seconds. Check that the spawn-runner hook starts runners, and read those runners' logs.", answer.given_up_count));
            }
            let server_now = answer.server_date.as_deref().and_then(|d| chrono::DateTime::parse_from_rfc2822(d).ok()).map_or_else(now_ms, |at| at.timestamp_millis() as f64);
            for hint in &answer.hints {
                let Some(started) = hint.get("queue_wait_started_at").and_then(Value::as_str).and_then(parse_time) else { continue };
                health.queue_waited((server_now - started) / 1000.0, hint.get("spawn_reason").and_then(Value::as_str));
            }
        }
        let seats: Vec<Value> = answer.hints.iter().take(wanted).cloned().collect();
        for extra in answer.hints.iter().skip(wanted) {
            context.line(&format!(
                "[runner:orchestrator] server over-returned hint session={} (got {}, max={wanted}) \u{2014} nacking retryably",
                field(extra, "session_uuid"),
                answer.hints.len()
            ));
            let nack = Nack {
                session_uuid: extra.get("session_uuid").and_then(Value::as_str).unwrap_or_default().to_string(),
                attempt: extra.get("attempt").cloned().unwrap_or(json!(0)),
                error: "orchestrator: server over-returned hints (>max)".into(),
                retryable: true,
                failure_kind: None,
                user_message: None,
            };
            if let Err(failure) = context.nack(nack, &context.nack_stop()).await {
                context.line(&format!("[runner:orchestrator] nack of over-returned hint failed: {failure} \u{2014} lease expiry will re-admit"));
            }
        }
        let budget = wanted.saturating_sub(seats.len());
        let standby: Vec<Value> = if settings.min_idle > 0 { answer.warm_hints.iter().take(budget).cloned().collect() } else { Vec::new() };
        if answer.warm_hints.len() > standby.len() {
            context.log.debug(&format!(
                "[runner:orchestrator] dropping {} warm hint(s) (budget={budget}, minIdle={})",
                answer.warm_hints.len() - standby.len(),
                settings.min_idle
            ));
        }
        let draining = context.draining();
        let left_ms = context.drain.as_ref().and_then(|d| *d.abort_at.lock().unwrap()).map_or(0.0, |at| at.saturating_duration_since(Instant::now()).as_millis() as f64);
        let room = !draining || (!context.abort.is_cancelled() && left_ms >= settings.hook_timeout_ms + 2.0 * hook::KILL_GRACE_MS);
        let (start, give_back, warm) = if room { (seats, Vec::new(), standby.clone()) } else { (Vec::new(), seats, Vec::new()) };
        if draining {
            context.summary.lock().unwrap().started += start.len() + warm.len();
            for hint in &start {
                context.line(&format!(
                    "[runner:orchestrator] stop: starting session={} attempt={} jti={}, which the poll in flight brought: {}s of the shutdown drain are left",
                    field(hint, "session_uuid"),
                    field(hint, "attempt"),
                    field(hint, "jti"),
                    (left_ms / 1000.0).floor() as i64
                ));
            }
            if !room && !standby.is_empty() {
                context.summary.lock().unwrap().standby_dropped += standby.len();
                context.line(&format!(
                    "[runner:orchestrator] stop: not starting {} standby runner(s) that the poll in flight brought: too little of the shutdown drain is left. The server asks for them again once their lease has ended",
                    standby.len()
                ));
            }
        }
        if !start.is_empty() {
            context.line(&format!("[runner:orchestrator] dispatching {} hint(s) (concurrency={concurrency})", start.len()));
        }
        if !warm.is_empty() {
            context.line(&format!("[runner:orchestrator] dispatching {} warm hint(s) (min_idle={})", warm.len(), settings.min_idle));
        }
        for hint in start {
            running.spawn(serve_hint(context.clone(), hint, answer.server_date.clone(), false));
        }
        for hint in give_back {
            running.spawn(hand_back(context.clone(), hint));
        }
        for hint in warm {
            running.spawn(serve_hint(context.clone(), hint, answer.server_date.clone(), true));
        }
        let jittered = (interval * (1.0 + JITTER * (2.0 * rand_unit() - 1.0))).round();
        pause(jittered, context.stopping()).await;
    }
    while running.join_next().await.is_some() {}
    if let Some(noted) = noted {
        noted.abort();
    }
    context.note_stop();
    let summary = context.summary.lock().unwrap();
    if let Some(at) = summary.at {
        context.line(&format!(
            "[runner:orchestrator] stop summary: poll_in_flight={} hooks_running={} started_after_stop={} handed_back={} standby_dropped={} hooks_ok={} hooks_failed={} hooks_stopped={} nacks_failed={} aborted={} seconds={:.1}",
            u8::from(summary.poll_in_flight),
            summary.hooks_running,
            summary.started,
            summary.handed_back,
            summary.standby_dropped,
            summary.hooks_ok,
            summary.hooks_failed,
            summary.hooks_stopped,
            summary.nacks_failed,
            u8::from(context.abort.is_cancelled()),
            at.elapsed().as_secs_f64()
        ));
    }
    ended
}
