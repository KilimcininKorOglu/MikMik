use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Map, Value};

use super::storage::{self, WriteFailed};
use super::{GatewayAuth, STORAGE_KEY};

#[derive(Clone, Debug)]
pub(crate) enum Outcome {
    Saved { replaced: Option<GatewayAuth>, replaced_entry: Option<String> },
    Failed { replaced: Option<GatewayAuth>, replaced_entry: Option<String>, message: String },
    Untouched { message: String },
}

impl Outcome {
    pub(crate) fn message(&self) -> Option<&str> {
        match self {
            Outcome::Saved { .. } => None,
            Outcome::Failed { message, .. } | Outcome::Untouched { message } => Some(message),
        }
    }

    fn replaced(&self) -> Option<&GatewayAuth> {
        match self {
            Outcome::Saved { replaced, .. } | Outcome::Failed { replaced, .. } => replaced.as_ref(),
            Outcome::Untouched { .. } => None,
        }
    }
}

fn set_entry(record: &mut Map<String, Value>, host: &str, entry: Option<&str>) -> Option<String> {
    let mut entries = match record.remove("gatewayAllowlistEntries") {
        Some(Value::Object(entries)) => entries,
        _ => Map::new(),
    };
    let previous = entries.remove(host).and_then(|value| value.as_str().map(str::to_string));
    if let Some(entry) = entry {
        entries.insert(host.to_string(), json!(entry));
    }
    if !entries.is_empty() {
        record.insert("gatewayAllowlistEntries".into(), Value::Object(entries));
    }
    previous
}

pub(crate) fn save(auth: &GatewayAuth, allowlist_entry: Option<&str>) -> Outcome {
    super::hold(Some(auth.clone()));
    let host = super::address::hostname(&auth.url);
    let mut started = false;
    let mut replaced = None;
    let mut replaced_entry = None;
    let result = storage::mutate(|root| {
        let record = root.as_object_mut().expect("object");
        started = true;
        replaced = record.remove(STORAGE_KEY).as_ref().and_then(GatewayAuth::from_json);
        record.insert(STORAGE_KEY.into(), auth.to_json());
        replaced_entry = set_entry(record, &host, allowlist_entry);
        true
    });
    match result {
        Ok(_) => Outcome::Saved { replaced, replaced_entry },
        Err(WriteFailed(warning)) if started => Outcome::Failed { replaced, replaced_entry, message: format!("Failed to persist gateway credential: {warning}") },
        Err(WriteFailed(error)) => Outcome::Untouched { message: error },
    }
}

pub(crate) fn undo(auth: &GatewayAuth, previous: Option<Arc<GatewayAuth>>, outcome: &Outcome) {
    if super::held().is_some_and(|held| held.same_sign_in(auth)) {
        super::hold_arc(previous);
    }
    let (replaced, replaced_entry) = match outcome {
        Outcome::Untouched { .. } => return,
        Outcome::Saved { replaced, replaced_entry } | Outcome::Failed { replaced, replaced_entry, .. } => (replaced.clone(), replaced_entry.clone()),
    };
    let host = super::address::hostname(&auth.url);
    let result = storage::mutate(|root| {
        let record = root.as_object_mut().expect("object");
        if !record.get(STORAGE_KEY).and_then(GatewayAuth::from_json).is_some_and(|stored| stored.same_sign_in(auth)) {
            return false;
        }
        record.remove(STORAGE_KEY);
        if let Some(replaced) = &replaced {
            record.insert(STORAGE_KEY.into(), replaced.to_json());
        }
        set_entry(record, &host, replaced_entry.as_deref());
        true
    });
    if let Err(WriteFailed(warning)) = result {
        super::log("WARN", &format!("[gateway-login] could not put the previous credential back in secure storage: {warning}"));
    }
}

pub(crate) async fn revoke_undone(auth: &GatewayAuth, held_before: Option<&GatewayAuth>, outcome: &Outcome, pinned: bool) {
    if held_before.is_some_and(|held| held.same_sign_in(auth)) || outcome.replaced().is_some_and(|replaced| replaced.same_sign_in(auth)) {
        super::log("INFO", "[gateway-login] the undone sign-in is for the account still signed in at this gateway; not revoking it");
        return;
    }
    revoke(auth, pinned).await;
}

fn failure(error: &reqwest::Error) -> String {
    let kind = if error.is_timeout() { "timeout" } else if error.is_connect() { "network" } else { "http" };
    let status = error.status().map_or("none".to_string(), |status| status.as_u16().to_string());
    format!("{kind}, code=none, status={status}")
}

async fn advertised_revocation(url: &str, client: &reqwest::Client) -> Option<String> {
    let response = client.get(format!("{url}/.well-known/oauth-authorization-server")).header("user-agent", super::user_agent()).timeout(Duration::from_secs(5)).send().await;
    let body = match response.and_then(reqwest::Response::error_for_status) {
        Ok(response) => response.json::<Value>().await.ok(),
        Err(error) => {
            super::log("WARN", &format!("[gateway-logout] gateway metadata read failed ({}); continuing with local logout", failure(&error)));
            return None;
        }
    };
    body?.get("revocation_endpoint").and_then(Value::as_str).map(str::to_string)
}

async fn revoke_one(client: &reqwest::Client, endpoint: &str, form: &[(&str, &str)], what: &str) {
    let body = form.iter().map(|(key, value)| format!("{}={}", urlencode(key), urlencode(value))).collect::<Vec<_>>().join("&");
    let sent = client
        .post(endpoint)
        .header("content-type", "application/x-www-form-urlencoded")
        .header("user-agent", super::user_agent())
        .body(body)
        .send()
        .await
        .and_then(reqwest::Response::error_for_status);
    match sent {
        Ok(_) => super::log("DEBUG", &format!("[gateway-logout] revoked the gateway {what}")),
        Err(error) => super::log("WARN", &format!("[gateway-logout] gateway {what} revoke failed ({}); continuing with local logout", failure(&error))),
    }
}

pub(crate) fn urlencode(text: &str) -> String {
    let mut out = String::new();
    for byte in text.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'*' | b'-' | b'.' | b'_' => out.push(byte as char),
            b' ' => out.push('+'),
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

pub(crate) async fn revoke(auth: &GatewayAuth, pinned: bool) {
    let pin = if pinned { storage::pinned_fingerprint(&super::address::hostname(&auth.url)).ok().flatten() } else { None };
    let client = match super::tls::client(pin.as_deref(), &auth.url, 5000) {
        Ok(client) => client,
        Err(error) => {
            super::log("WARN", &format!("[gateway-logout] gateway client failed ({}); continuing with local logout", failure(&error)));
            return;
        }
    };
    let endpoint = match &auth.revocation_endpoint {
        Some(endpoint) => Some(endpoint.clone()),
        None => advertised_revocation(&auth.url, &client).await,
    };
    let Some(endpoint) = endpoint else {
        super::log("INFO", "[gateway-logout] no revocation endpoint known for this gateway; sign-out ends the session on this machine only");
        return;
    };
    let Some(endpoint) = super::address::same_origin(&auth.url, Some(&endpoint)) else {
        super::log("WARN", "[gateway-logout] revocation endpoint is not on the gateway host; skipping the revoke");
        return;
    };
    let session_form = [("token", auth.jwt.as_str())];
    let session = revoke_one(&client, &endpoint, &session_form, "session");
    match &auth.idp_refresh_token {
        Some(refresh) => {
            let refresh_form = [("token", refresh.as_str()), ("token_type_hint", "refresh_token")];
            let refresh = revoke_one(&client, &endpoint, &refresh_form, "refresh token");
            futures_util::join!(session, refresh);
        }
        None => session.await,
    }
}

pub(crate) fn remove_discarded(auth: &GatewayAuth) {
    let same = |other: &GatewayAuth| other.url == auth.url && other.jwt == auth.jwt;
    if super::held().is_some_and(|held| same(&held)) {
        super::hold(None);
    }
    let result = storage::mutate(|root| {
        let record = root.as_object_mut().expect("object");
        if !record.get(STORAGE_KEY).and_then(GatewayAuth::from_json).is_some_and(|stored| same(&stored)) {
            return false;
        }
        record.remove(STORAGE_KEY);
        true
    });
    if let Err(WriteFailed(warning)) = result {
        super::log("WARN", &format!("[gateway-login] could not remove the discarded credential from secure storage: {warning}"));
    }
}
