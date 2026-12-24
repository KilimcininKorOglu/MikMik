//! The server that a Remote Control session uses, together with the credential
//! for it. One value holds both, so a token never reaches the other server.

use std::time::{Duration, Instant};

use serde_json::json;

use super::relay_rules as relay;
use super::repl::{self, Failure};
use crate::util::ValueExt;
use crate::{cloud, config};

const URL_KEY: &str = "mikmikRelayUrl";
const TOKEN_KEY: &str = "mikmikRelayToken";
const URL_ENV: &str = "MIKMIK_RELAY_URL";
/// The relay that the person agreed to use, in `~/.claude.json`. It is not the
/// consent for claude.ai, which Claude Code also reads.
const SEEN_KEY: &str = "mikmikRelaySeen";

pub(super) const RELAY_REJECTED: &str =
    "The relay rejected the token \u{2014} check mikmikRelayToken or MIKMIK_RELAY_TOKEN, then run /remote-control";
/// A code that lives longer than this is not one that a relay gives.
const LONGEST_CODE_LIFETIME: u64 = 60 * 60;

/// It has no `Debug`, because the token must not reach a log.
#[derive(Clone, Default, PartialEq, Eq)]
pub enum Endpoint {
    #[default]
    ClaudeAi,
    /// A relay of this person's own.
    Relay { url: String, token: String },
}

impl Endpoint {
    pub fn is_relay(&self) -> bool {
        matches!(self, Endpoint::Relay { .. })
    }

    pub fn base(&self) -> String {
        match self {
            Endpoint::ClaudeAi => repl::api_base(),
            Endpoint::Relay { url, .. } => url.clone(),
        }
    }

    pub async fn token(&self) -> Option<String> {
        match self {
            Endpoint::ClaudeAi => super::api::access_token().await,
            Endpoint::Relay { token, .. } => Some(token.clone()),
        }
    }

    /// The token that repeats a refused request. A relay has one fixed token,
    /// so its refusal is final.
    pub(super) async fn renewed(&self, refused: &str) -> Option<String> {
        if self.is_relay() || !crate::oauth::refresh_stored(true).await {
            return None;
        }
        Some(cloud::claude_ai_token().unwrap_or_else(|| refused.to_string()))
    }

    /// The failure of a refused sign-in. `sign_in` says how to restore the one
    /// to claude.ai.
    pub(super) fn rejected(&self, sign_in: &str) -> Failure {
        match self {
            Endpoint::ClaudeAi => Failure::auth(sign_in),
            Endpoint::Relay { .. } => Failure::terminal(RELAY_REJECTED),
        }
    }

    pub(super) fn not_created(&self) -> Failure {
        Failure::terminal(match self {
            Endpoint::ClaudeAi => "Session creation failed \u{2014} see debug log".to_string(),
            Endpoint::Relay { url, .. } => format!("Could not reach the relay at {url} \u{2014} run /remote-control to retry"),
        })
    }

    /// Where a person opens the session. `page` is the public address of the
    /// relay, when it differs from the one this computer uses.
    pub(super) fn session_url(&self, cse: &str, page: Option<&str>) -> String {
        match self {
            Endpoint::ClaudeAi => repl::session_url(cse),
            Endpoint::Relay { url, .. } => format!("{}/#session={cse}", page.unwrap_or(url)),
        }
    }
}

/// The server that the settings name for `/remote-control`. A relay that is
/// set up only in part is an error, so the session never goes to claude.ai
/// against the wish of the person.
pub fn configured() -> Result<Endpoint, String> {
    let url = config::trusted_text(URL_KEY, URL_ENV).map_err(unusable)?;
    let token = config::trusted_text(TOKEN_KEY, relay::TOKEN_ENV).map_err(unusable)?;
    named(url, token).map_err(unusable)
}

fn unusable(error: String) -> String {
    format!("Remote Control cannot use your relay: {error}.")
}

fn named(url: Option<String>, token: Option<String>) -> Result<Endpoint, String> {
    match (url, token) {
        (None, None) => Ok(Endpoint::ClaudeAi),
        (Some(url), Some(token)) => {
            let url = relay::base_url(&url).map_err(|error| format!("{URL_KEY} ({URL_ENV}) is not valid, {error}"))?;
            relay::check_token(&token).map_err(|error| format!("{TOKEN_KEY} ({}) is not valid, {error}", relay::TOKEN_ENV))?;
            Ok(Endpoint::Relay { url, token })
        }
        (Some(_), None) => Err(format!("{URL_KEY} is set, but {TOKEN_KEY} ({}) is not", relay::TOKEN_ENV)),
        (None, Some(_)) => Err(format!("{TOKEN_KEY} is set, but {URL_KEY} ({URL_ENV}) is not")),
    }
}

/// Why `/remote-control` cannot start in a terminal session.
pub async fn refusal() -> Option<String> {
    match configured() {
        Ok(Endpoint::ClaudeAi) => cloud::remote_control_refusal().await,
        _ if config::remote_control_off_in_settings() => Some(cloud::RC_SETTINGS_DISABLED.to_string()),
        Ok(Endpoint::Relay { .. }) => cloud::bridge_policy_refusal().await,
        Err(error) => Some(error),
    }
}

/// Whether `--remote-control` starts a session. It also starts for a relay
/// that is not usable, because the screen then shows the error.
pub async fn starts_on_request() -> bool {
    refusal().await.is_none() || relay_named() && configured().is_err()
}

/// Whether the settings name a relay and leave Remote Control on. A relay that
/// is not usable counts too, because the command is what reports the error.
pub fn relay_named() -> bool {
    !config::remote_control_off_in_settings() && !matches!(configured(), Ok(Endpoint::ClaudeAi))
}

/// The address of the relay that `/remote-control` uses.
pub fn relay_url() -> Option<String> {
    match configured() {
        Ok(Endpoint::Relay { url, .. }) => Some(url),
        _ => None,
    }
}

pub fn relay_offered() -> bool {
    !crate::env_registry::env_bool("CLAUDE_CODE_REMOTE") && relay_named()
}

pub fn command_listed() -> bool {
    cloud::remote_control_command_listed() || relay_offered()
}

/// Whether the person agreed to Remote Control before, through claude.ai or
/// through the relay at `relay`.
pub fn consented(relay: Option<&str>) -> bool {
    let root = config::global_root_shared();
    match relay {
        Some(url) => root.str_at(SEEN_KEY) == Some(url),
        None => root.bool_at("remoteDialogSeen") == Some(true),
    }
}

pub fn note_consent(relay: Option<&str>) {
    match relay {
        Some(url) => config::set_global_path(&[SEEN_KEY], Some(json!(url))),
        None => config::set_global_path(&["remoteDialogSeen"], Some(json!(true))),
    }
}

/// Whether Remote Control can still start as the consent dialog described it,
/// through claude.ai or through the relay at `relay`.
pub fn still_offered(relay: Option<&str>) -> bool {
    if config::remote_control_off_in_settings() || cloud::remote_control_policy_lock().is_some() {
        return false;
    }
    match (configured(), relay) {
        (Ok(Endpoint::ClaudeAi), None) => cloud::remote_control_by_plan(),
        (Ok(Endpoint::Relay { url, .. }), Some(asked)) => url == asked,
        _ => false,
    }
}

/// A code that signs one phone in to the relay.
pub struct Pairing {
    pub code: String,
    pub until: Instant,
}

pub async fn pairing(endpoint: Endpoint) -> Option<Pairing> {
    if !endpoint.is_relay() {
        return None;
    }
    let Ok(Some((200, answer))) = repl::signed_post(&endpoint, "/v1/relay/pairing", &json!({})).await else { return None };
    let in_address = |byte: u8| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_');
    let code = answer.non_empty_str("code").filter(|code| code.bytes().all(in_address))?;
    let lifetime = answer.u64_at("expires_in")?.min(LONGEST_CODE_LIFETIME);
    Some(Pairing { code: code.to_string(), until: Instant::now() + Duration::from_secs(lifetime) })
}

#[cfg(test)]
#[path = "endpoint_tests.rs"]
mod tests;
