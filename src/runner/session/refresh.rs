use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde_json::Value;
use tokio::io::AsyncWriteExt;

use super::super::api::{self, Api};
use super::super::start::{duration, jwt_exp, jwt_payload, Log};

const BUFFER_MS: f64 = 300_000.0;
const RETRY_MS: f64 = 60_000.0;
const FALLBACK_MS: f64 = 1_800_000.0;
const ACK_GRACE: Duration = Duration::from_millis(90_000);
const LABEL: &str = "self-hosted-runner-session";

static NEXT_REQUEST: AtomicU64 = AtomicU64::new(0);

pub(in crate::runner) fn plan(label: &str, session: &str, token: &str, elapsed_ms: f64, renewed: bool, now_ms: f64) -> Result<(f64, String), String> {
    let Some(exp) = jwt_exp(token) else {
        let prefix: String = token.chars().take(15).collect();
        return Err(format!("[{label}:token] Could not decode JWT expiry for sessionId={session}, token prefix={prefix}\u{2026}, keeping existing timer"));
    };
    let expires = chrono::DateTime::from_timestamp_millis((exp * 1000.0) as i64).map(|d| d.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string()).unwrap_or_default();
    let lifetime = jwt_payload(token).and_then(|p| p.get("iat").and_then(Value::as_f64)).filter(|iat| *iat < exp).map_or(f64::INFINITY, |iat| (exp - iat) * 1000.0);
    let left = (exp * 1000.0 - now_ms).min(lifetime - elapsed_ms);
    let buffer = BUFFER_MS.min((left * 0.2).floor().max(1000.0));
    let due = left - buffer;
    let mut wait = due.max(0.0);
    if renewed && lifetime.is_finite() {
        let floor = if due > 0.0 { RETRY_MS } else { BUFFER_MS };
        wait = due.max(floor.min(lifetime * 0.2));
    } else if renewed && due <= 0.0 {
        wait = RETRY_MS;
    }
    let line = if due <= 0.0 {
        let when = if wait > 0.0 { format!("refreshing in {} (new token already due; pausing to avoid a loop)", duration(wait)) } else { "refreshing immediately".to_string() };
        format!("[{label}:token] Token for sessionId={session} expires={expires} (past or within buffer), {when}")
    } else {
        format!("[{label}:token] Scheduled token refresh for sessionId={session} in {} (expires={expires}, buffer={}s)", duration(wait), (buffer / 1000.0).round())
    };
    Ok((wait, line))
}

use crate::util::now_ms_frac as now_ms;

pub(super) struct Delivery {
    stdin: tokio::sync::Mutex<Option<tokio::process::ChildStdin>>,
    pending: Mutex<Vec<(String, &'static str, Instant)>>,
}

impl Delivery {
    pub(super) fn new(stdin: Option<tokio::process::ChildStdin>) -> Self {
        Self { stdin: tokio::sync::Mutex::new(stdin), pending: Mutex::new(Vec::new()) }
    }

    async fn write(&self, line: &str) -> bool {
        let mut stdin = self.stdin.lock().await;
        let Some(pipe) = stdin.as_mut() else { return false };
        pipe.write_all(line.as_bytes()).await.is_ok()
    }

    pub(super) async fn close(&self) {
        self.stdin.lock().await.take();
    }

    async fn push(&self, session: &str, label: &'static str, variable: &str, token: &str, log: &Log) {
        if self.stdin.lock().await.is_none() {
            log.line(&format!("[runner:session] {label} refreshed for {session} but child stdin is not wired yet \u{2014} token NOT delivered; next interval will retry"));
            return;
        }
        let request = format!("shr-token-{label}-{}", NEXT_REQUEST.fetch_add(1, Ordering::SeqCst) + 1);
        self.pending.lock().unwrap().push((request.clone(), label, Instant::now()));
        let line = format!(
            "{{\"type\":\"update_environment_variables\",\"variables\":{{{}:{}}},\"request_id\":{}}}\n",
            serde_json::to_string(variable).unwrap_or_default(),
            serde_json::to_string(token).unwrap_or_default(),
            serde_json::to_string(&request).unwrap_or_default()
        );
        self.write(&line).await;
        log.line(&format!("[runner:session] {label} refreshed for {session} \u{2014} pushed to child via stdin [{request}]"));
    }

    fn sweep(&self, session: &str, log: &Log) {
        self.pending.lock().unwrap().retain(|(request, label, sent)| {
            if sent.elapsed() < ACK_GRACE {
                return true;
            }
            log.line(&format!(
                "[runner:session] WARNING: {label} update {request} for {session} was never acked by the child \u{2014} the stdin control channel may be severed (wrapper backgrounding without <&0?). Token rotation is NOT reaching the child; it will 401 at token TTL. See docs/self-hosted-runners-guide.md \u{a7} \"The child must keep the runner's stdin\"."
            ));
            false
        });
    }

    pub(super) fn ack(&self, line: &str, log: &Log) {
        if !line.contains("shr-token-") {
            return;
        }
        let Ok(value) = serde_json::from_str::<Value>(line) else { return };
        if value.get("type").and_then(Value::as_str) != Some("control_response") {
            return;
        }
        let Some(request) = value.pointer("/response/request_id").and_then(Value::as_str).filter(|r| r.starts_with("shr-token-")) else { return };
        let mut pending = self.pending.lock().unwrap();
        if let Some(at) = pending.iter().position(|(id, _, _)| id == request) {
            let (id, label, sent) = pending.remove(at);
            log.line(&format!("[runner:session] {label} update {id} acked by child ({}ms)", sent.elapsed().as_millis()));
        }
    }
}

pub(super) struct Refresher<'a> {
    pub(super) api: &'a Api,
    pub(super) session: &'a str,
    pub(super) token: String,
    pub(super) issued: Instant,
    pub(super) delivery: &'a Delivery,
    pub(super) ingress: Option<PathBuf>,
    pub(super) export: bool,
    pub(super) gone: &'a AtomicBool,
    pub(super) log: &'a Log,
}

impl Refresher<'_> {
    async fn deliver(&self, token: &str) {
        if self.export {
            crate::runtime_env::set_var("CLAUDE_CODE_SESSION_ACCESS_TOKEN", token);
        }
        if let Some(file) = &self.ingress {
            super::write_ingress_token(file, token, self.log).await;
        }
        self.delivery.sweep(self.session, self.log);
        self.delivery.push(self.session, "session_token", "CLAUDE_CODE_SESSION_ACCESS_TOKEN", token, self.log).await;
        if token.starts_with("sk-ant-apst01-") {
            self.delivery.push(self.session, "inference_token", "CLAUDE_CODE_OAUTH_TOKEN", token, self.log).await;
        }
    }

    async fn session_gone(&self) {
        if self.gone.swap(true, Ordering::SeqCst) {
            return;
        }
        let session = self.session;
        self.log.line(&format!("[runner:session] {session} refreshToken says session gone server-side \u{2014} sending end_session to child"));
        self.delivery
            .write(&format!("{{\"type\":\"control_request\",\"request_id\":{},\"request\":{{\"subtype\":\"end_session\",\"reason\":\"session_not_found\"}}}}\n", serde_json::to_string(&format!("runner-session-gone-{session}")).unwrap_or_default()))
            .await;
    }

    pub(super) async fn run(self) {
        let debug = |line: String| self.log.debug(&line);
        let session = self.session;
        let mut current = self.token.clone();
        let mut wait = match plan(LABEL, session, &current, self.issued.elapsed().as_secs_f64() * 1000.0, false, now_ms()) {
            Ok((wait, line)) => {
                debug(line);
                wait
            }
            Err(line) => return debug(line),
        };
        loop {
            tokio::time::sleep(Duration::from_millis(wait as u64)).await;
            let mut failures = 0u32;
            let fresh = loop {
                match self.api.refresh_token(&current).await {
                    Ok(fresh) => break fresh,
                    Err(error) if api::session_gone(&error) => return self.session_gone().await,
                    Err(error) => {
                        debug(format!("[{LABEL}:token] getAccessToken threw for sessionId={session}: {error}"));
                        failures += 1;
                        debug(format!("[{LABEL}:token] No OAuth token available for refresh, sessionId={session} (failure {failures})"));
                        tokio::time::sleep(Duration::from_millis(RETRY_MS as u64)).await;
                    }
                }
            };
            let prefix: String = fresh.chars().take(15).collect();
            debug(format!("[{LABEL}:token] Refreshing token for sessionId={session}: new token prefix={prefix}\u{2026}"));
            self.deliver(&fresh).await;
            current = fresh;
            wait = match plan(LABEL, session, &current, 0.0, true, now_ms()) {
                Ok((wait, line)) => {
                    debug(line);
                    wait
                }
                Err(_) => {
                    debug(format!("[{LABEL}:token] Non-JWT token \u{2014} scheduled fallback refresh for sessionId={session} in {}", duration(FALLBACK_MS)));
                    FALLBACK_MS
                }
            };
        }
    }
}

#[cfg(test)]
mod tests;
