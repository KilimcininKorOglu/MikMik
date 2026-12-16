use crate::api::ApiClient;
use reqwest::header::HeaderMap;
use serde_json::{json, Value};
use std::sync::OnceLock;
use tokio::sync::watch;

const PROBE_MODEL: &str = "claude-haiku-4-5-20251001";
const PROBE_BETAS: &str = "oauth-2025-04-20,interleaved-thinking-2025-05-14,redact-thinking-2026-02-12,\
thinking-token-count-2026-05-13,context-management-2025-06-27,prompt-caching-scope-2026-01-05";

static PROBE: OnceLock<watch::Receiver<bool>> = OnceLock::new();

fn probe_body(api: &ApiClient, model: &str) -> anyhow::Result<(Value, crate::api::RequestScope)> {
    let scope = api.request_scope()?;
    let account = crate::config::global_oauth_account()
        .and_then(|record| record.get("accountUuid").and_then(Value::as_str).map(str::to_string))
        .unwrap_or_default();
    let body = json!({
        "model": model,
        "max_tokens": 1,
        "messages": [{"role": "user", "content": "quota"}],
        "metadata": {
            "user_id": json!({
                "device_id": crate::config::machine_id(),
                "account_uuid": account,
                "session_id": scope.session_id(),
            })
            .to_string(),
        },
    });
    Ok((body, scope))
}

fn observe(status: u16, headers: &HeaderMap) {
    if status == 429 {
        crate::quota_state::observe_rejection(headers, &Value::Null, true, false);
    } else {
        crate::quota_state::observe_response(headers, true);
    }
}

pub fn start(api: &ApiClient, bare: bool) -> anyhow::Result<()> {
    if bare || !api.claude_ai_subscriber() || crate::config::essential_traffic_only() || PROBE.get().is_some() {
        return Ok(());
    }
    let (body, scope) = probe_body(api, PROBE_MODEL)?;
    let (tx, rx) = watch::channel(false);
    if PROBE.set(rx).is_err() {
        return Ok(());
    }
    let api = api.clone();
    tokio::spawn(async move {
        if let Some((status, headers)) = api.quota_probe(&body, PROBE_BETAS, Some(&scope)).await {
            observe(status, &headers);
        }
        let _ = tx.send(true);
    });
    Ok(())
}

pub async fn probe(api: &ApiClient, model: &str) -> Option<crate::quota_state::Limits> {
    if !api.claude_ai_subscriber() || crate::config::essential_traffic_only() {
        return None;
    }
    let (body, scope) = probe_body(api, model).ok()?;
    let betas = api.helper_betas(model).join(",");
    let (status, headers) = api.quota_probe(&body, &betas, Some(&scope)).await?;
    observe(status, &headers);
    (status != 429).then(crate::quota_state::current)
}

pub async fn settled() -> bool {
    let Some(rx) = PROBE.get() else { return false };
    let mut rx = rx.clone();
    rx.wait_for(|done| *done).await.is_ok() && crate::quota_state::observed()
}
