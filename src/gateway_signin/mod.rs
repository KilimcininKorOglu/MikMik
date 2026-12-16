pub(crate) mod address;
pub(crate) mod device;
pub(crate) mod host;
pub(crate) mod idp;
pub(crate) mod json_login;
pub(crate) mod logout;
pub(crate) mod managed;
pub(crate) mod networks;
pub(crate) mod refresh;
pub(crate) mod restore;
pub(crate) mod save;
pub(crate) mod selection;
pub(crate) mod status;
pub(crate) mod storage;
pub(crate) mod tls;
pub(crate) mod usage;

#[cfg(test)]
mod tests;

use std::sync::Arc;

use serde_json::{json, Map, Value};

pub(crate) const SESSION_EXPIRED: &str = "Cloud gateway session expired \u{2014} run /login to reconnect.";

pub(crate) const STORAGE_KEY: &str = "enterpriseGateway";

pub(crate) use crate::util::now_ms_i64 as now_ms;

pub(crate) struct State<T: 'static> {
    #[cfg(not(test))]
    inner: parking_lot::Mutex<T>,
    #[cfg(test)]
    inner: &'static std::thread::LocalKey<std::cell::RefCell<T>>,
}

impl<T: 'static> State<T> {
    #[cfg(not(test))]
    pub(crate) const fn new(value: T) -> Self {
        State { inner: parking_lot::Mutex::new(value) }
    }

    #[cfg(test)]
    pub(crate) const fn local(key: &'static std::thread::LocalKey<std::cell::RefCell<T>>) -> Self {
        State { inner: key }
    }

    #[cfg(not(test))]
    pub(crate) fn with<R>(&self, edit: impl FnOnce(&mut T) -> R) -> R {
        edit(&mut self.inner.lock())
    }

    #[cfg(test)]
    pub(crate) fn with<R>(&self, edit: impl FnOnce(&mut T) -> R) -> R {
        self.inner.with(|cell| edit(&mut cell.borrow_mut()))
    }
}

macro_rules! state {
    ($vis:vis $name:ident: $ty:ty = $init:expr) => {
        #[cfg(not(test))]
        $vis static $name: $crate::gateway_signin::State<$ty> = $crate::gateway_signin::State::new($init);
        #[cfg(test)]
        $vis static $name: $crate::gateway_signin::State<$ty> = {
            thread_local! {
                static LOCAL: std::cell::RefCell<$ty> = const { std::cell::RefCell::new($init) };
            }
            $crate::gateway_signin::State::local(&LOCAL)
        };
    };
}
pub(crate) use state;

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct GatewayAuth {
    pub url: String,
    pub jwt: String,
    pub expires_at: i64,
    pub token_endpoint: Option<String>,
    pub revocation_endpoint: Option<String>,
    pub idp_refresh_token: Option<String>,
    pub email: Option<String>,
    pub vouched_at_login: Option<bool>,
    pub organization_uuid: Option<String>,
    pub unpinned: bool,
    pub host_verdict: Option<Value>,
}

impl GatewayAuth {
    pub(crate) fn to_json(&self) -> Value {
        let mut record = Map::new();
        record.insert("url".into(), json!(self.url));
        record.insert("jwt".into(), json!(self.jwt));
        record.insert("expiresAt".into(), json!(self.expires_at));
        if let Some(endpoint) = &self.token_endpoint {
            record.insert("tokenEndpoint".into(), json!(endpoint));
        }
        if let Some(endpoint) = &self.revocation_endpoint {
            record.insert("revocationEndpoint".into(), json!(endpoint));
        }
        if let Some(token) = &self.idp_refresh_token {
            record.insert("idpRefreshToken".into(), json!(token));
        }
        if let Some(email) = &self.email {
            record.insert("email".into(), json!(email));
        }
        if let Some(vouched) = self.vouched_at_login {
            record.insert("vouchedAtLogin".into(), json!(vouched));
        }
        if let Some(organization) = &self.organization_uuid {
            record.insert("organizationUuid".into(), json!(organization));
        }
        if self.unpinned {
            record.insert("unpinned".into(), json!(true));
        }
        Value::Object(record)
    }

    pub(crate) fn from_json(value: &Value) -> Option<GatewayAuth> {
        let text = |key: &str| value.get(key).and_then(Value::as_str).map(str::to_string);
        Some(GatewayAuth {
            url: text("url")?,
            jwt: text("jwt")?,
            expires_at: value.get("expiresAt").and_then(Value::as_f64)? as i64,
            token_endpoint: text("tokenEndpoint"),
            revocation_endpoint: text("revocationEndpoint"),
            idp_refresh_token: text("idpRefreshToken"),
            email: text("email"),
            vouched_at_login: value.get("vouchedAtLogin").and_then(Value::as_bool),
            organization_uuid: text("organizationUuid"),
            unpinned: value.get("unpinned").and_then(Value::as_bool) == Some(true),
            host_verdict: None,
        })
    }

    pub(crate) fn pinned(&self) -> bool {
        !self.unpinned
    }

    pub(crate) fn expired(&self) -> bool {
        self.expires_at <= now_ms()
    }

    pub(crate) fn same_sign_in(&self, other: &GatewayAuth) -> bool {
        self.url == other.url && self.token_endpoint == other.token_endpoint && self.email == other.email
    }
}

state!(HELD: Option<Arc<GatewayAuth>> = None);

pub(crate) fn held() -> Option<Arc<GatewayAuth>> {
    HELD.with(|held| held.clone())
}

pub(crate) fn hold(auth: Option<GatewayAuth>) -> Option<Arc<GatewayAuth>> {
    let auth = auth.map(Arc::new);
    HELD.with(|held| *held = auth.clone());
    auth
}

pub(crate) fn hold_arc(auth: Option<Arc<GatewayAuth>>) {
    HELD.with(|held| *held = auth);
}

pub(crate) fn still_held(auth: &Arc<GatewayAuth>) -> bool {
    HELD.with(|held| held.as_ref().is_some_and(|held| Arc::ptr_eq(held, auth)))
}

pub(crate) fn provider_is_gateway() -> bool {
    held().is_some()
}

pub(crate) fn user_agent() -> String {
    format!("claude-code/{}", crate::config::VERSION)
}

pub(crate) fn log(level: &str, message: &str) {
    crate::skills::debug_log_at(level, message);
}

pub(crate) fn jwt_payload(token: &str) -> Option<Value> {
    use base64::Engine as _;
    let token = token.strip_prefix("sk-ant-si-").unwrap_or(token);
    let parts: Vec<&str> = token.split('.').collect();
    if parts.len() != 3 || parts[1].is_empty() {
        return None;
    }
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(parts[1].trim_end_matches('=')).ok()?;
    serde_json::from_slice(&bytes).ok()
}

pub(crate) fn jwt_expiry(token: &str) -> Option<f64> {
    jwt_payload(token)?.get("exp")?.as_f64()
}

pub(crate) fn subject(auth: &GatewayAuth) -> Option<String> {
    if !auth.pinned() {
        return None;
    }
    jwt_payload(&auth.jwt)?.get("sub")?.as_str().filter(|sub| !sub.is_empty()).map(str::to_string)
}

pub(crate) fn cut_utf16(text: &str, limit: usize) -> String {
    let mut out = String::new();
    let mut units = 0;
    for c in text.chars() {
        let width = c.len_utf16();
        if units + width > limit {
            break;
        }
        units += width;
        out.push(c);
    }
    out
}

pub(crate) fn utf16_len(text: &str) -> usize {
    text.encode_utf16().count()
}

pub(crate) fn strip_controls(text: &str) -> String {
    static ESCAPES: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"[\x1b\x{9b}][\[\]()#;?]*(?:(?:(?:(?:;[-a-zA-Z\d/#&.:=?%@~_]+)*|[a-zA-Z\d]+(?:;[-a-zA-Z\d/#&.:=?%@~_]*)*)?(?:\x07|\x1b\x5c|\x{9c}))|(?:(?:\d{1,4}(?:;\d{0,4})*)?[\dA-PR-TZcf-nq-uy=><~]))").unwrap()
    });
    static CONTROLS: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(r"[\p{Cc}\p{Cf}\u{2028}\u{2029}]").unwrap());
    CONTROLS.replace_all(&ESCAPES.replace_all(text, ""), "").into_owned()
}

pub(crate) fn clean(text: &str) -> String {
    strip_controls(text).trim().to_string()
}

pub(crate) fn display_text(text: &str, limit: usize) -> String {
    static TICKS: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new("[`\u{ff40}\u{02cb}\u{1fef}\u{2035}]").unwrap());
    static MARKS: std::sync::LazyLock<fancy_regex::Regex> = std::sync::LazyLock::new(|| fancy_regex::Regex::new(r"(?<![^\s\p{P}])\p{M}+").unwrap());
    let head = cut_utf16(text, limit * 8);
    let plain = plain_text(&head);
    let normal = crate::unicode_norm::nfc(&plain);
    let ticked = TICKS.replace_all(&normal, "'");
    let unmarked = MARKS.replace_all(&ticked, "").into_owned();
    if utf16_len(&unmarked) > limit {
        format!("{}\u{2026}", cut_utf16(&unmarked, limit))
    } else {
        unmarked
    }
}

fn plain_text(text: &str) -> String {
    static ESCAPES: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r"\x1b\[[\x30-\x3f]*[\x20-\x2f]*[\x40-\x7e]|\x1b[\]PX^_][^\x1b\x07]*(?:\x07|\x1b\\)").unwrap());
    static CONTROLS: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(r"[\p{Cc}\p{Cf}\u{2028}\u{2029}]+").unwrap());
    static SPACES: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(r" {2,}").unwrap());
    let mut out = text.to_string();
    for _ in 0..4 {
        let next = ESCAPES.replace_all(&out, "").into_owned();
        if next == out {
            break;
        }
        out = next;
    }
    let spaced = CONTROLS.replace_all(&out, " ");
    SPACES.replace_all(&spaced, " ").trim().to_string()
}
