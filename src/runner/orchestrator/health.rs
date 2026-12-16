use crate::plugin_eval::results::js_number;
use crate::runner::start::Log;
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const PREFIX: &str = "claude_code_self_hosted_orchestrator";
const HOOK_BUCKETS: [f64; 10] = [0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 20.0, 30.0, 60.0];
const WAIT_BUCKETS: [f64; 14] = [0.5, 1.0, 2.5, 5.0, 10.0, 20.0, 40.0, 80.0, 160.0, 320.0, 640.0, 1280.0, 2560.0, 5120.0];
pub(super) const POLL_ERROR_KINDS: [&str; 5] = ["transport", "timeout", "5xx", "429", "4xx"];
const REASONS: [&str; 9] = ["session_created", "no_runner_registered", "hook_failed", "runner_lost", "runner_reported_failure", "resumed", "requeued", "server_retry", "prewarm"];
const REASON_LABELS: [&str; 11] = [
    "session_created",
    "no_runner_registered",
    "hook_failed",
    "runner_lost",
    "runner_reported_failure",
    "resumed",
    "requeued",
    "server_retry",
    "prewarm",
    "other",
    "none",
];
const BUSY_RETRY_MS: u64 = 1500;

#[derive(Clone, Debug)]
struct Histogram {
    buckets: Vec<u64>,
    count: u64,
    sum: f64,
}

impl Histogram {
    fn new(bounds: &[f64]) -> Histogram {
        Histogram { buckets: vec![0; bounds.len()], count: 0, sum: 0.0 }
    }

    fn observe(&mut self, bounds: &[f64], value: f64) {
        self.sum += value;
        self.count += 1;
        for (bucket, bound) in self.buckets.iter_mut().zip(bounds) {
            if value <= *bound {
                *bucket += 1;
            }
        }
    }
}

pub(super) fn reason_label(reason: Option<&str>) -> &'static str {
    match reason {
        None | Some("") => "none",
        Some(reason) => REASONS.iter().find(|known| **known == reason).copied().unwrap_or("other"),
    }
}

fn escape(text: &str) -> String {
    text.replace('\\', "\\\\").replace('"', "\\\"").replace('\n', "\\n")
}

fn iso(ms: f64) -> Option<String> {
    (ms > 0.0).then(|| chrono::DateTime::from_timestamp_millis(ms as i64).map(|at| at.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string())).flatten()
}

pub(super) use crate::util::now_ms_frac as now_ms;

#[derive(Clone, Copy, Debug)]
pub(super) struct QueueCounts {
    pub pending: i64,
    pub backing_off: i64,
    pub circuit_broken: i64,
}

pub(super) struct State {
    pub orchestrator_uuid: String,
    pub hostname: String,
    pub version: String,
    pub pool_id: String,
    pub connected: bool,
    pub last_poll_at: f64,
    pub last_hint_at: f64,
    pub last_hook_ok_at: f64,
    pub last_warm_hook_ok_at: f64,
    pub last_error: Option<String>,
    pub clock_skew_ms: Option<f64>,
    pub queue_counts: Option<QueueCounts>,
    pub pool_pending_session_count: Option<i64>,
    pub pool_active_session_count: Option<i64>,
    pub warm_hints_dispatched: u64,
    pub hooks_ok: u64,
    pub hooks_retryable: u64,
    pub hooks_non_retryable: u64,
    hook_durations: Histogram,
    pub poll_errors: [u64; 5],
    pub given_up_lease_expiry: u64,
    pub given_up_hook_declined: u64,
    pub given_up_retries_exhausted: u64,
    queue_waits: Histogram,
    queue_waits_by_reason: Vec<Histogram>,
    pub scm: Option<super::scm::Status>,
}

impl State {
    pub(super) fn new(orchestrator_uuid: &str, hostname: &str, pool_id: &str) -> State {
        State {
            orchestrator_uuid: orchestrator_uuid.into(),
            hostname: hostname.into(),
            version: crate::config::VERSION.into(),
            pool_id: pool_id.into(),
            connected: false,
            last_poll_at: 0.0,
            last_hint_at: 0.0,
            last_hook_ok_at: 0.0,
            last_warm_hook_ok_at: 0.0,
            last_error: None,
            clock_skew_ms: None,
            queue_counts: None,
            pool_pending_session_count: None,
            pool_active_session_count: None,
            warm_hints_dispatched: 0,
            hooks_ok: 0,
            hooks_retryable: 0,
            hooks_non_retryable: 0,
            hook_durations: Histogram::new(&HOOK_BUCKETS),
            poll_errors: [0; 5],
            given_up_lease_expiry: 0,
            given_up_hook_declined: 0,
            given_up_retries_exhausted: 0,
            queue_waits: Histogram::new(&WAIT_BUCKETS),
            queue_waits_by_reason: REASON_LABELS.iter().map(|_| Histogram::new(&WAIT_BUCKETS)).collect(),
            scm: None,
        }
    }

    pub(super) fn hook_took(&mut self, seconds: f64) {
        self.hook_durations.observe(&HOOK_BUCKETS, seconds);
    }

    pub(super) fn queue_waited(&mut self, seconds: f64, reason: Option<&str>) {
        let seconds = seconds.max(0.0);
        self.queue_waits.observe(&WAIT_BUCKETS, seconds);
        let label = reason_label(reason);
        let index = REASON_LABELS.iter().position(|known| *known == label).unwrap_or(REASON_LABELS.len() - 1);
        self.queue_waits_by_reason[index].observe(&WAIT_BUCKETS, seconds);
    }

    pub(super) fn poll_failed(&mut self, kind: &str) {
        if let Some(index) = POLL_ERROR_KINDS.iter().position(|known| *known == kind) {
            self.poll_errors[index] += 1;
        }
    }

    pub(super) fn healthz(&self) -> String {
        json!({
            "status": "ok",
            "orchestrator_uuid": self.orchestrator_uuid,
            "hostname": self.hostname,
            "version": self.version,
            "pool_id": self.pool_id,
            "connected": self.connected,
            "last_poll_at": iso(self.last_poll_at),
            "last_hint_at": iso(self.last_hint_at),
            "last_hook_ok_at": iso(self.last_hook_ok_at),
            "last_warm_hook_ok_at": iso(self.last_warm_hook_ok_at),
            "last_error": self.last_error,
            "clock_skew_ms": self.clock_skew_ms.map(js_value),
            "queue_counts": self.queue_counts.map(|q| json!({"pending": q.pending, "backing_off": q.backing_off, "circuit_broken": q.circuit_broken})),
            "pool_pending_session_count": self.pool_pending_session_count,
            "pool_active_session_count": self.pool_active_session_count,
            "warm_hints_dispatched": self.warm_hints_dispatched,
            "scm_connector_connected": self.scm.as_ref().map(|scm| scm.connected),
            "scm_connector": self.scm.as_ref().map(|scm| json!({
                "connected": scm.connected,
                "last_connected_at": iso(scm.last_connected_at),
                "last_error": scm.last_error,
                "reconnects": scm.reconnects,
                "requests_forwarded": scm.requests_forwarded,
            })),
        })
        .to_string()
    }

    pub(super) fn metrics(&self, now: f64) -> String {
        let o = PREFIX;
        let age = if self.last_poll_at > 0.0 { (now - self.last_poll_at) / 1000.0 } else { 0.0 };
        let mut n = String::new();
        let mut put = |line: String| {
            n.push_str(&line);
            n.push('\n');
        };
        let identity = format!(
            "version=\"{}\",pool_id=\"{}\",orchestrator_uuid=\"{}\",hostname=\"{}\"",
            escape(&self.version),
            escape(&self.pool_id),
            escape(&self.orchestrator_uuid),
            escape(&self.hostname)
        );
        put(format!("# HELP {o}_info Self-hosted orchestrator identity (info-style gauge; value is always 1)."));
        put(format!("# TYPE {o}_info gauge"));
        put(format!("{o}_info{{{identity}}} 1"));
        put(format!("# HELP {o}_connected 1 when the last PollSpawnHints returned successfully; 0 on transport/5xx error."));
        put(format!("# TYPE {o}_connected gauge"));
        put(format!("{o}_connected {}", u8::from(self.connected)));
        put(format!("# HELP {o}_last_poll_age_seconds Seconds since the last PollSpawnHints attempt (success or failure)."));
        put(format!("# TYPE {o}_last_poll_age_seconds gauge"));
        put(format!("{o}_last_poll_age_seconds {}", js_number(age)));
        put(format!("# HELP {o}_queue_pending_sessions Spawn-hint queue rows claimable right now (eta < now, unclaimed, not circuit-broken). Server-side aggregate for this environment."));
        put(format!("# TYPE {o}_queue_pending_sessions gauge"));
        if let Some(q) = self.queue_counts {
            put(format!("{o}_queue_pending_sessions {}", q.pending));
        }
        put(format!("# HELP {o}_queue_backing_off_sessions Spawn-hint queue rows in retry backoff (nacked retryable; eta in the future). Server-side aggregate for this environment."));
        put(format!("# TYPE {o}_queue_backing_off_sessions gauge"));
        if let Some(q) = self.queue_counts {
            put(format!("{o}_queue_backing_off_sessions {}", q.backing_off));
        }
        put(format!("# HELP {o}_queue_circuit_broken_sessions Spawn-hint queue rows circuit-broken (nacked non-retryable; operator must RetrySpawnHint to re-admit). Server-side aggregate for this environment."));
        put(format!("# TYPE {o}_queue_circuit_broken_sessions gauge"));
        if let Some(q) = self.queue_counts {
            put(format!("{o}_queue_circuit_broken_sessions {}", q.circuit_broken));
        }
        put(format!("# HELP {o}_pool_pending_sessions Total sessions currently waiting on a runner for this environment (the UI \"N ahead of you\" number). Autoscale on this, not on queue_pending_sessions."));
        put(format!("# TYPE {o}_pool_pending_sessions gauge"));
        if let Some(count) = self.pool_pending_session_count {
            put(format!("{o}_pool_pending_sessions {count}"));
        }
        put(format!("# HELP {o}_pool_active_sessions Sessions currently assigned to an alive runner in this environment (the server's environment-wide sum of the per-runner _active_sessions gauges). Environment-wide aggregate \u{2014} identical on every orchestrator for one environment; use MAX not SUM across orchestrator instances."));
        put(format!("# TYPE {o}_pool_active_sessions gauge"));
        if let Some(count) = self.pool_active_session_count {
            put(format!("{o}_pool_active_sessions {count}"));
        }
        put(format!("# HELP {o}_warm_hints_dispatched_total Standby (warm) hints dispatched since process start."));
        put(format!("# TYPE {o}_warm_hints_dispatched_total counter"));
        put(format!("{o}_warm_hints_dispatched_total {}", self.warm_hints_dispatched));
        put(format!("# HELP {o}_spawn_hooks_total spawn-runner hook outcomes since process start (exit-code contract: ok=0, retryable=1/timeout/signal, non_retryable=>=2/ENOENT/EACCES). Counts orchestrator hook invocations (seat + warm), NOT runner child spawns \u{2014} NOT comparable to the runner's sessions_started_total (capacity>1, warm environments, and per-runner re-spawns all diverge them)."));
        put(format!("# TYPE {o}_spawn_hooks_total counter"));
        put(format!("{o}_spawn_hooks_total{{result=\"ok\"}} {}", self.hooks_ok));
        put(format!("{o}_spawn_hooks_total{{result=\"retryable\"}} {}", self.hooks_retryable));
        put(format!("{o}_spawn_hooks_total{{result=\"non_retryable\"}} {}", self.hooks_non_retryable));
        put(format!("# HELP {o}_spawn_hook_duration_seconds Wall-clock seconds per spawn-runner hook run (all outcomes; seat + warm)."));
        put(format!("# TYPE {o}_spawn_hook_duration_seconds histogram"));
        for (bound, count) in HOOK_BUCKETS.iter().zip(&self.hook_durations.buckets) {
            put(format!("{o}_spawn_hook_duration_seconds_bucket{{le=\"{}\"}} {count}", js_number(*bound)));
        }
        put(format!("{o}_spawn_hook_duration_seconds_bucket{{le=\"+Inf\"}} {}", self.hook_durations.count));
        put(format!("{o}_spawn_hook_duration_seconds_sum {}", js_number(self.hook_durations.sum)));
        put(format!("{o}_spawn_hook_duration_seconds_count {}", self.hook_durations.count));
        put(format!("# HELP {o}_session_queue_wait_seconds Seconds each session waited in the queue before the orchestrator claimed it for spawn (HTTP Date header - SpawnHint.queue_wait_started_at; seat hints only). For p50/p99 queue-time SLOs and \"queue wait > N\" alerting."));
        put(format!("# TYPE {o}_session_queue_wait_seconds histogram"));
        for (bound, count) in WAIT_BUCKETS.iter().zip(&self.queue_waits.buckets) {
            put(format!("{o}_session_queue_wait_seconds_bucket{{le=\"{}\"}} {count}", js_number(*bound)));
        }
        put(format!("{o}_session_queue_wait_seconds_bucket{{le=\"+Inf\"}} {}", self.queue_waits.count));
        put(format!("{o}_session_queue_wait_seconds_sum {}", js_number(self.queue_waits.sum)));
        put(format!("{o}_session_queue_wait_seconds_count {}", self.queue_waits.count));
        put(format!("# HELP {o}_session_queue_wait_by_reason_seconds Seconds a session waited in the queue before the orchestrator claimed it: the observations of {o}_session_queue_wait_seconds, by the reason Anthropic gave for the spawn hint (CLAUDE_RUNNER_SPAWN_REASON). reason=\"session_created\": a new session, first try; reason=\"resumed\": a released or paused session that was re-opened, first try. A retry counts under its own reason. reason=\"none\": no reason given; reason=\"other\": a reason this version does not know."));
        put(format!("# TYPE {o}_session_queue_wait_by_reason_seconds histogram"));
        for (reason, histogram) in REASON_LABELS.iter().zip(&self.queue_waits_by_reason) {
            for (bound, count) in WAIT_BUCKETS.iter().zip(&histogram.buckets) {
                put(format!("{o}_session_queue_wait_by_reason_seconds_bucket{{reason=\"{reason}\",le=\"{}\"}} {count}", js_number(*bound)));
            }
            put(format!("{o}_session_queue_wait_by_reason_seconds_bucket{{reason=\"{reason}\",le=\"+Inf\"}} {}", histogram.count));
            put(format!("{o}_session_queue_wait_by_reason_seconds_sum{{reason=\"{reason}\"}} {}", js_number(histogram.sum)));
            put(format!("{o}_session_queue_wait_by_reason_seconds_count{{reason=\"{reason}\"}} {}", histogram.count));
        }
        put(format!("# HELP {o}_poll_errors_total PollSpawnHints request failures by error kind (transport=no HTTP response; timeout=client deadline; 5xx/429/4xx by status). All five series present from process start so rate() works and absent() means process-down."));
        put(format!("# TYPE {o}_poll_errors_total counter"));
        for (kind, count) in POLL_ERROR_KINDS.iter().zip(self.poll_errors) {
            put(format!("{o}_poll_errors_total{{error_kind=\"{kind}\"}} {count}"));
        }
        put(format!("# HELP {o}_sessions_given_up_total Times since process start that Anthropic gave up starting a runner for a session, as its answers to this orchestrator said. lease_expiry: at least ten tries in a row gave no runner, the last because none registered in time. retries_exhausted: at least ten in a row gave none, the last by a retryable failure that this orchestrator reported. Tries that never reached an orchestrator count among the ten. hook_declined: this orchestrator reported a non-retryable failure (the hook exited 2 or more, could not be executed, or was not run because a session label has a value that --hook-label does not allow). Each give-up is counted by at most one instance; SUM across instances."));
        put(format!("# TYPE {o}_sessions_given_up_total counter"));
        put(format!("{o}_sessions_given_up_total{{cause=\"lease_expiry\"}} {}", self.given_up_lease_expiry));
        put(format!("{o}_sessions_given_up_total{{cause=\"hook_declined\"}} {}", self.given_up_hook_declined));
        put(format!("{o}_sessions_given_up_total{{cause=\"retries_exhausted\"}} {}", self.given_up_retries_exhausted));
        put(format!("# HELP {o}_clock_skew_seconds Local-minus-server clock skew from the most recent PollSpawnHints Date header. Sample omitted until measured."));
        put(format!("# TYPE {o}_clock_skew_seconds gauge"));
        if let Some(skew) = self.clock_skew_ms {
            put(format!("{o}_clock_skew_seconds {}", js_number(skew / 1000.0)));
        }
        put(format!("# HELP {o}_scm_connector_connected 1 when the standing SCM connector WebSocket is OPEN; 0 when dialing/backing off. Series absent when --scm-connector-host is not set."));
        put(format!("# TYPE {o}_scm_connector_connected gauge"));
        if let Some(scm) = &self.scm {
            put(format!("{o}_scm_connector_connected {}", u8::from(scm.connected)));
        }
        put(format!("# HELP {o}_scm_connector_requests_forwarded_total Cumulative HTTP requests proxied to the configured SCM host since process start."));
        put(format!("# TYPE {o}_scm_connector_requests_forwarded_total counter"));
        if let Some(scm) = &self.scm {
            put(format!("{o}_scm_connector_requests_forwarded_total {}", scm.requests_forwarded));
        }
        n
    }
}

fn js_value(value: f64) -> Value {
    if value.fract() == 0.0 && value.abs() < 9e15 {
        json!(value as i64)
    } else {
        json!(value)
    }
}

pub(super) type Shared = Arc<Mutex<State>>;

fn reply(status: &str, headers: &[(&str, String)], body: &str) -> Vec<u8> {
    let mut head = format!("HTTP/1.1 {status}\r\n");
    for (name, value) in headers {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    head.push_str("Connection: close\r\n\r\n");
    let mut bytes = head.into_bytes();
    bytes.extend_from_slice(body.as_bytes());
    bytes
}

async fn serve_one(mut stream: tokio::net::TcpStream, state: Shared) {
    let mut pending = Vec::new();
    let mut chunk = [0u8; 8192];
    let end = loop {
        if let Some(end) = pending.windows(4).position(|w| w == b"\r\n\r\n") {
            break end;
        }
        if pending.len() > 65_536 {
            return;
        }
        match stream.read(&mut chunk).await {
            Ok(0) | Err(_) => return,
            Ok(n) => pending.extend_from_slice(&chunk[..n]),
        }
    };
    let head = String::from_utf8_lossy(&pending[..end]).into_owned();
    let mut request_line = head.lines().next().unwrap_or_default().split(' ');
    let (method, url) = (request_line.next().unwrap_or_default(), request_line.next().unwrap_or_default());
    let answer = if method == "GET" && url == "/metrics" {
        let text = state.lock().unwrap().metrics(now_ms());
        reply("200 OK", &[("Content-Type", "text/plain; version=0.0.4; charset=utf-8".into()), ("Content-Length", text.len().to_string())], &text)
    } else if method == "GET" && url == "/readyz" {
        let (status, text) = if state.lock().unwrap().connected { ("200 OK", "ok\n") } else { ("503 Service Unavailable", "not ready\n") };
        reply(status, &[("Content-Type", "text/plain".into()), ("Content-Length", text.len().to_string())], text)
    } else if method != "GET" || url != "/healthz" {
        reply("404 Not Found", &[("Content-Type", "text/plain".into()), ("Content-Length", "10".into())], "not found\n")
    } else {
        let text = state.lock().unwrap().healthz();
        reply("200 OK", &[("Content-Type", "application/json".into()), ("Content-Length", text.len().to_string())], &text)
    };
    let _ = stream.write_all(&answer).await;
    let _ = stream.shutdown().await;
}

fn listen_message(error: &std::io::Error, host: Option<&str>, port: u16) -> String {
    let (code, words) = match crate::platform::errno(&error) {
        Some(libc::EADDRINUSE) => ("EADDRINUSE", "address already in use"),
        Some(libc::EACCES) => ("EACCES", "permission denied"),
        Some(libc::EADDRNOTAVAIL) => ("EADDRNOTAVAIL", "address not available"),
        _ => ("EIO", "i/o error"),
    };
    match host {
        Some(host) => format!("listen {code}: {words} {host}:{port}"),
        None => format!("listen {code}: {words} :::{port}"),
    }
}

async fn bind(host: Option<&str>, port: u16) -> std::io::Result<tokio::net::TcpListener> {
    match host {
        Some(host) => tokio::net::TcpListener::bind((host, port)).await,
        None => match tokio::net::TcpListener::bind(("::", port)).await {
            Err(error) if matches!(crate::platform::errno(&error), Some(libc::EAFNOSUPPORT | libc::EADDRNOTAVAIL)) => tokio::net::TcpListener::bind(("0.0.0.0", port)).await,
            other => other,
        },
    }
}

pub(super) fn listen(port: u16, host: Option<String>, state: Shared, log: Log) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut tries = 0;
        let listener = loop {
            match bind(host.as_deref(), port).await {
                Ok(listener) => break listener,
                Err(error) if crate::platform::errno(&error) == Some(libc::EADDRINUSE) && tries == 0 => {
                    tries += 1;
                    log.line(&format!("[runner:warn] /healthz port {port} busy, retrying in {BUSY_RETRY_MS}ms"));
                    tokio::time::sleep(std::time::Duration::from_millis(BUSY_RETRY_MS)).await;
                }
                Err(error) => {
                    log.line(&format!("[runner:warn] /healthz listener failed on port {port}: {} \u{2014} continuing without health endpoint", listen_message(&error, host.as_deref(), port)));
                    return;
                }
            }
        };
        let bound = listener.local_addr().map(|a| a.port()).unwrap_or(port);
        log.line(&format!("[runner:health] orchestrator /healthz and /metrics listening on {}:{bound}", host.as_deref().unwrap_or("")));
        while let Ok((stream, _)) = listener.accept().await {
            tokio::spawn(serve_one(stream, state.clone()));
        }
    })
}
