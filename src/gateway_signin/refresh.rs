use std::sync::Arc;

use futures_util::future::{BoxFuture, FutureExt, Shared};

use super::device::{self, Failure};
use super::storage::{self, WriteFailed};
use super::{state, tls, GatewayAuth, STORAGE_KEY};

const REFRESH_WINDOW_MS: i64 = 300_000;

state!(IN_FLIGHT: Option<Shared<BoxFuture<'static, ()>>> = None);

pub(crate) fn in_flight() -> Option<Shared<BoxFuture<'static, ()>>> {
    IN_FLIGHT.with(|slot| slot.clone())
}

pub(crate) async fn ensure_fresh(force: bool) {
    if host_managed_unpinned() {
        let _ = super::restore::from_environment();
    }
    let Some(held) = super::held() else { return };
    let Some(refresh_token) = held.idp_refresh_token.clone() else { return };
    if !force && held.expires_at - super::now_ms() >= REFRESH_WINDOW_MS {
        return;
    }
    if let Some(running) = in_flight() {
        running.await;
        return;
    }
    let running: Shared<BoxFuture<'static, ()>> = async move {
        renew(held, refresh_token).await;
        IN_FLIGHT.with(|slot| *slot = None);
    }
    .boxed()
    .shared();
    IN_FLIGHT.with(|slot| *slot = Some(running.clone()));
    running.await;
}

fn host_managed_unpinned() -> bool {
    crate::config::env_flag("CLAUDE_CODE_PROVIDER_MANAGED_BY_HOST") == Some(true) && super::held().is_some_and(|held| held.unpinned)
}

async fn renew(held: Arc<GatewayAuth>, refresh_token: String) {
    let endpoint = held.token_endpoint.clone().unwrap_or_else(|| format!("{}/oauth/token", held.url));
    if super::address::same_origin(&held.url, Some(&endpoint)).is_none() {
        warn_failure("Gateway token endpoint changed origin");
        return;
    }
    let pin = match storage::request_pin(&held.url, held.pinned()) {
        Ok(pin) => pin,
        Err(error) => {
            warn_failure(&error);
            return;
        }
    };
    let client = match tls::client(pin.as_deref(), &endpoint, 10_000) {
        Ok(client) => client,
        Err(error) => {
            warn_failure(&tls::error_text(&error));
            return;
        }
    };
    let answered = device::post_form(&client, &held.url, &endpoint, &[("grant_type", "refresh_token"), ("refresh_token", refresh_token.as_str())]).await;
    match answered {
        Ok(body) => {
            let Some(tokens) = device::tokens(&body) else {
                super::log("DEBUG", "[gateway-refresh] malformed response; will retry later");
                return;
            };
            if !super::still_held(&held) {
                super::log("DEBUG", "[gateway-refresh] auth changed mid-refresh; discarding");
                return;
            }
            let expires_at = super::now_ms() + (tokens.expires_in * 1000.0) as i64;
            persist(&held, &refresh_token, |base| GatewayAuth {
                url: base.url.clone(),
                jwt: tokens.access_token.clone(),
                expires_at,
                idp_refresh_token: tokens.refresh_token.clone().or_else(|| base.idp_refresh_token.clone()),
                token_endpoint: base.token_endpoint.clone(),
                revocation_endpoint: base.revocation_endpoint.clone(),
                email: base.email.clone(),
                vouched_at_login: base.vouched_at_login,
                organization_uuid: base.organization_uuid.clone(),
                unpinned: false,
                host_verdict: None,
            });
            super::log("DEBUG", "[gateway-refresh] refreshed gateway JWT");
        }
        Err(failure) if failure.oauth_error() == Some("invalid_grant") => {
            if !super::still_held(&held) {
                super::log("DEBUG", "[gateway-refresh] auth changed mid-refresh; discarding invalid_grant");
                return;
            }
            super::log("WARN", "[gateway-refresh] IdP rejected refresh token; clearing it");
            persist(&held, &refresh_token, |base| GatewayAuth { idp_refresh_token: None, ..base.clone() });
        }
        Err(failure) => warn_failure(&failure_text(&failure)),
    }
}

fn failure_text(failure: &Failure) -> String {
    match failure {
        Failure::Http { status, .. } => format!("Request failed with status code {status}"),
        Failure::Network(text) | Failure::Other(text) => text.clone(),
        Failure::Timeout => "timeout of 10000ms exceeded".into(),
    }
}

fn warn_failure(text: &str) {
    if tls::is_pin_mismatch(text) {
        super::log("WARN", &format!("[gateway-refresh] certificate changed since sign-in: {text}"));
    } else if text.contains(storage::PIN_STORE_SYMLINK) {
        super::log("WARN", &format!("[gateway-refresh] pin store is a symlink and was refused: {text}"));
    } else {
        super::log("DEBUG", &format!("[gateway-refresh] transient failure: {text}"));
    }
}

fn persist(held: &Arc<GatewayAuth>, refresh_token: &str, build: impl Fn(&GatewayAuth) -> GatewayAuth) {
    let mut next = build(held);
    let result = storage::mutate(|root| {
        let Some(stored) = root.get(STORAGE_KEY).and_then(GatewayAuth::from_json) else { return false };
        if stored.idp_refresh_token.as_deref() != Some(refresh_token) {
            next = stored;
            return false;
        }
        if !super::still_held(held) {
            return false;
        }
        next = build(&stored);
        root[STORAGE_KEY] = next.to_json();
        true
    });
    if let Err(WriteFailed(warning)) = result {
        super::log("WARN", &format!("[gateway-refresh] secureStorage write failed; applying refreshed credential in-memory only: {warning}"));
    }
    if !super::still_held(held) {
        super::log("DEBUG", "[gateway-refresh] auth changed during persist; discarding outcome");
        return;
    }
    super::hold(Some(next));
}

pub(crate) async fn bearer() -> Result<Option<(String, String)>, &'static str> {
    ensure_fresh(false).await;
    let Some(held) = super::held() else { return Ok(None) };
    if held.pinned() && held.expired() {
        super::restore::adopt_renewal(&held).await;
    }
    if let Some(message) = expired_message() {
        return Err(message);
    }
    Ok(super::held().map(|held| (held.url.clone(), held.jwt.clone())))
}

pub(crate) fn expired_message() -> Option<&'static str> {
    let held = super::held()?;
    if !held.expired() || host_managed_unpinned() {
        return None;
    }
    Some(if held.unpinned { "Cloud gateway token expired \u{2014} refresh ANTHROPIC_AUTH_TOKEN and restart." } else { super::SESSION_EXPIRED })
}
