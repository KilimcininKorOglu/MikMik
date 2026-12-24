//! What a session and `mikmik relay` agree on: a usable address, a usable
//! token and the length of the texts. The relay itself is in the crate
//! `mikmik-relay`.

use serde_json::{json, Map, Value};

pub const TOKEN_ENV: &str = "MIKMIK_RELAY_TOKEN";
const MIN_TOKEN: usize = 32;
/// The longest text of one block, in bytes.
pub const TEXT_LIMIT: usize = 64 * 1024;

pub fn is_loopback(host: &str) -> bool {
    let ip = host.trim_start_matches('[').trim_end_matches(']').parse::<std::net::IpAddr>();
    host.eq_ignore_ascii_case("localhost") || ip.is_ok_and(|ip| ip.is_loopback())
}

/// The address of a relay without its trailing slash. Everything that a session
/// shows passes through it, so an open network needs HTTPS.
pub fn base_url(text: &str) -> Result<String, String> {
    let url = reqwest::Url::parse(text.trim()).map_err(|_| "it is not a valid address".to_string())?;
    let host = url.host_str().unwrap_or_default();
    if host.is_empty() || !matches!(url.scheme(), "https" | "http") {
        return Err("it must start with https://".into());
    }
    if url.scheme() == "http" && !is_loopback(host) {
        return Err("it must start with https://, because http:// is only allowed on this computer".into());
    }
    if !is_bare(&url) {
        return Err("it must hold only the scheme, the host and the port".into());
    }
    Ok(url.origin().ascii_serialization())
}

fn is_bare(url: &reqwest::Url) -> bool {
    url.path() == "/" && url.query().is_none() && url.fragment().is_none() && url.username().is_empty() && url.password().is_none()
}

pub fn check_token(token: &str) -> Result<(), String> {
    if token.len() < MIN_TOKEN {
        return Err(format!("it must have at least {MIN_TOKEN} characters"));
    }
    if !token.bytes().all(|byte| byte.is_ascii_graphic()) {
        return Err("it must hold only visible ASCII characters and no space".into());
    }
    Ok(())
}

/// Shortens the texts of a frame that the relay would cut anyway. A text stays
/// just over the limit, so that the relay still marks it as cut.
pub fn shorten(frame: &Value) -> Value {
    clip(frame, TEXT_LIMIT + 4).0
}

/// Cuts a text at a character boundary. The flag tells whether it was cut.
pub fn cut(text: &str, limit: usize) -> (&str, bool) {
    if text.len() <= limit {
        return (text, false);
    }
    (&text[..text.floor_char_boundary(limit)], true)
}

/// Shortens the long strings of an input. The flag tells whether it changed.
pub fn clip(value: &Value, limit: usize) -> (Value, bool) {
    match value {
        Value::String(text) => {
            let (text, truncated) = cut(text, limit);
            (json!(text), truncated)
        }
        Value::Array(items) => {
            let clipped: Vec<(Value, bool)> = items.iter().map(|item| clip(item, limit)).collect();
            let truncated = clipped.iter().any(|(_, truncated)| *truncated);
            (clipped.into_iter().map(|(item, _)| item).collect(), truncated)
        }
        Value::Object(fields) => {
            let mut truncated = false;
            let fields: Map<String, Value> = fields
                .iter()
                .map(|(key, item)| {
                    let (item, cut) = clip(item, limit);
                    truncated |= cut;
                    (key.clone(), item)
                })
                .collect();
            (Value::Object(fields), truncated)
        }
        other => (other.clone(), false),
    }
}
