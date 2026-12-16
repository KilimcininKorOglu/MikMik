use super::{storage, tls, GatewayAuth, STORAGE_KEY};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Restored {
    pub restored_from_store: bool,
    pub saved_sign_in_found: bool,
    pub store_off_limits: bool,
}

super::state!(LAST: Restored = Restored { restored_from_store: false, saved_sign_in_found: false, store_off_limits: false });

pub(crate) fn last() -> Restored {
    LAST.with(|last| *last)
}

pub(crate) fn store_off_limits() -> bool {
    if crate::config::env_flag("CLAUDE_CODE_PROVIDER_MANAGED_BY_HOST") == Some(true) {
        return true;
    }
    let args: Vec<String> = crate::argv::args().collect();
    if args.get(1).map(String::as_str) != Some("mcp") || args.get(2).map(String::as_str) != Some("serve") {
        return false;
    }
    let rest = &args[3..];
    match rest.first().map(String::as_str) {
        Some("--transport=http") => true,
        Some("--transport") => rest.get(1).map(String::as_str) == Some("http"),
        _ => false,
    }
}

pub(crate) fn from_environment() -> Result<bool, String> {
    if crate::config::env_flag("CLAUDE_CODE_USE_GATEWAY") != Some(true) {
        return Ok(false);
    }
    let env = |name: &str| std::env::var(name).ok().filter(|value| !value.is_empty());
    let (base, token) = (env("ANTHROPIC_BASE_URL"), env("ANTHROPIC_AUTH_TOKEN"));
    let (Some(base), Some(token)) = (base, token) else {
        let missing = if env("ANTHROPIC_BASE_URL").is_none() { "ANTHROPIC_BASE_URL is missing" } else { "no ANTHROPIC_AUTH_TOKEN and no token on a gateway descriptor / snapshot" };
        super::log("WARN", &format!("CLAUDE_CODE_USE_GATEWAY is set but {missing}; ignoring"));
        return Ok(false);
    };
    let held = super::held();
    if held.as_ref().is_some_and(|held| held.pinned() || held.jwt == token) {
        return Ok(true);
    }
    let url = match held.as_ref().map(|held| held.url.clone()) {
        Some(url) => url,
        None => super::address::normalize(&base).map_err(|error| format!("CLAUDE_CODE_USE_GATEWAY is set but ANTHROPIC_BASE_URL is invalid: {error}"))?,
    };
    let expires_at = super::jwt_expiry(&token).map_or(9_007_199_254_740_991, |exp| (exp * 1000.0) as i64);
    super::hold(Some(GatewayAuth {
        url,
        jwt: token,
        expires_at,
        token_endpoint: None,
        revocation_endpoint: None,
        idp_refresh_token: None,
        email: None,
        vouched_at_login: None,
        organization_uuid: None,
        unpinned: true,
        host_verdict: held.and_then(|held| held.host_verdict.clone()),
    }));
    Ok(true)
}

pub(crate) async fn checked(record: &serde_json::Value, tell: bool, strict: bool) -> Option<GatewayAuth> {
    let auth = record.get(STORAGE_KEY).and_then(GatewayAuth::from_json)?;
    let host = super::address::hostname(&auth.url);
    let say = |text: &str| {
        if tell {
            eprintln!("{text}");
        }
    };
    let Some(pin) = record.pointer(&format!("/gatewayTrust/{}", storage::escape(&host))).and_then(|pin| pin.as_str()).map(str::to_string) else {
        say(&format!("Cloud gateway {host} is not trusted on this machine \u{2014} run /login to reconnect."));
        super::log("WARN", &format!("[gateway] no certificate is saved for {host}; the stored sign-in is not used"));
        return None;
    };
    if auth.expired() && auth.idp_refresh_token.is_none() {
        say(super::SESSION_EXPIRED);
        super::log("WARN", &format!("[gateway] the stored sign-in for {host} has expired and has no refresh token; it is not used"));
        return None;
    }
    if let Some(entry) = record.pointer(&format!("/gatewayAllowlistEntries/{}", storage::escape(&host))).and_then(|entry| entry.as_str()) {
        if !super::host::current_entry_ids().iter().any(|current| current == entry) {
            let text = format!("Not connected to Cloud gateway {host}: the saved sign-in has ended. Run /login. If that is refused, update Claude Code, or ask your administrator which version to use.");
            say(&text);
            super::log("WARN", &text);
            return None;
        }
    }
    if super::selection::refused(&auth.url) {
        let text = format!("Not connected to Cloud gateway {host}: your organization's settings name another gateway or none.");
        say(&text);
        super::log("WARN", &text);
        return None;
    }
    match tls::probe(&auth.url, 3000, None, None).await {
        Ok(probe) if probe.fingerprint != pin => {
            say(&format!("Cloud gateway {host} TLS certificate changed since you connected \u{2014} run /login to verify and reconnect."));
            super::log("WARN", &format!("[gateway] TLS fingerprint mismatch for {host}: pinned {pin}, live {}", probe.fingerprint));
            return None;
        }
        Ok(_) => {}
        Err(error) => {
            let pins_requests = auth.url.starts_with("https:") && tls::proxy_for(&auth.url).is_none();
            if !strict && pins_requests {
                super::log("WARN", &format!("[gateway] TLS fingerprint probe failed for {host} ({error}); the stored sign-in is not used"));
                return None;
            }
            super::log("DEBUG", &format!("[gateway] TLS fingerprint probe failed for {host} ({error}); proceeding without re-verify"));
        }
    }
    Some(auth)
}

pub(crate) async fn at_startup(tell: bool) -> Result<Restored, String> {
    LAST.with(|last| *last = Restored::default());
    if from_environment()? {
        return Ok(last());
    }
    if store_off_limits() {
        LAST.with(|last| last.store_off_limits = true);
        return Ok(last());
    }
    let record = storage::read();
    if record.get(STORAGE_KEY).is_some_and(|value| !value.is_null()) {
        LAST.with(|last| last.saved_sign_in_found = true);
    }
    if let Some(auth) = checked(&record, tell, true).await {
        super::hold(Some(auth));
        LAST.with(|last| last.restored_from_store = true);
    }
    Ok(last())
}

pub(crate) async fn adopt_renewal(expired: &std::sync::Arc<GatewayAuth>) {
    if store_off_limits() {
        return;
    }
    let record = storage::read();
    let Some(stored) = record.get(STORAGE_KEY).and_then(GatewayAuth::from_json) else { return };
    if stored.jwt == expired.jwt || stored.expires_at <= expired.expires_at {
        return;
    }
    let subject = super::subject(expired);
    if !stored.pinned() || !stored.same_sign_in(expired) || subject.is_none() || super::subject(&stored) != subject {
        super::log("WARN", "[gateway] the stored sign-in is not a renewal of this session\u{2019}s sign-in (gateway, token endpoint, account or kind differs, or the token names no subject); this session stays expired until /login here or a restart");
        return;
    }
    let Some(renewed) = checked(&record, false, false).await else {
        super::log("WARN", "[gateway] the stored sign-in did not pass the checks (reason above); this request fails as expired and the next one looks again");
        return;
    };
    if !super::still_held(expired) {
        return;
    }
    super::hold(Some(renewed));
    LAST.with(|last| last.restored_from_store = true);
    super::log("DEBUG", "[gateway] this session now uses the sign-in that a /login in another terminal stored");
}
