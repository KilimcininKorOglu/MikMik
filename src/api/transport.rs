use std::future::Future;
use std::io::Write;
use std::time::Duration;

pub(crate) fn tri_bool_in(get: &dyn Fn(&str) -> Option<String>, name: &str) -> Option<bool> {
    crate::env_registry::parse_tri(get(name).as_deref())
}

fn process_env(name: &str) -> Option<String> {
    crate::runtime_env::var(name).ok()
}

pub(crate) fn tri_bool(name: &str) -> Option<bool> {
    tri_bool_in(&process_env, name)
}

const DEFAULT_RETRIES: u32 = 10;
const WATCHDOG_RETRIES: u32 = 300;
const MAX_RETRIES_CEILING: u32 = 15;

pub(crate) fn retry_watchdog_in(get: &dyn Fn(&str) -> Option<String>) -> bool {
    tri_bool_in(get, "CLAUDE_CODE_RETRY_WATCHDOG") == Some(true)
}

pub(crate) fn retry_watchdog() -> bool {
    retry_watchdog_in(&process_env)
}

pub(crate) fn watchdog_all_errors_in(get: &dyn Fn(&str) -> Option<String>) -> bool {
    retry_watchdog_in(get) && get("CLAUDE_CODE_RETRY_WATCHDOG_SCOPE").map(|scope| scope.trim().to_string()).as_deref() != Some("capacity")
}

pub(crate) fn watchdog_budget_in(get: &dyn Fn(&str) -> Option<String>) -> Duration {
    Duration::from_millis(crate::env_registry::env_int_in(get, "CLAUDE_CODE_RETRY_WATCHDOG_MAX_WAIT_MS").map_or(86_400_000, |ms| ms as u64))
}

pub(crate) fn max_retries_in(get: &dyn Fn(&str) -> Option<String>) -> u32 {
    let watchdog = watchdog_all_errors_in(get);
    match crate::env_registry::env_int_in(get, "CLAUDE_CODE_MAX_RETRIES") {
        Some(retries) if retries >= 0 => {
            if retries > i64::from(MAX_RETRIES_CEILING) && !watchdog {
                static WARNED: std::sync::Once = std::sync::Once::new();
                WARNED.call_once(|| {
                    crate::skills::debug_log_at("warn", &format!("CLAUDE_CODE_MAX_RETRIES={retries} clamped to {MAX_RETRIES_CEILING}"));
                });
                MAX_RETRIES_CEILING
            } else {
                retries as u32
            }
        }
        _ if watchdog => WATCHDOG_RETRIES,
        _ => DEFAULT_RETRIES,
    }
}

pub(crate) fn max_retries() -> u32 {
    max_retries_in(&process_env)
}

pub(crate) fn api_timeout_ms_in(get: &dyn Fn(&str) -> Option<i64>) -> Option<i64> {
    get("API_TIMEOUT_MS")
}

fn api_timeout_ms() -> Option<i64> {
    api_timeout_ms_in(&crate::env_registry::env_int)
}

const SDK_TIMEOUT_CEILING_MS: i64 = 2_147_483_647;

pub(crate) fn header_timeout() -> Duration {
    let ms = api_timeout_ms().unwrap_or(600_000);
    Duration::from_millis(if ms > 0 { ms } else { SDK_TIMEOUT_CEILING_MS } as u64)
}

pub(crate) fn nonstreaming_timeout_ms_in(get: &dyn Fn(&str) -> Option<String>) -> i64 {
    match crate::env_registry::env_int_in(get, "API_TIMEOUT_MS") {
        Some(ms) if ms > 0 => ms.min(SDK_TIMEOUT_CEILING_MS),
        _ if crate::env_registry::env_bool_in(get, "CLAUDE_CODE_REMOTE") => 120_000,
        _ => 300_000,
    }
}

pub(crate) fn nonstreaming_timeout() -> Duration {
    Duration::from_millis(nonstreaming_timeout_ms_in(&process_env) as u64)
}

pub(crate) fn stainless_timeout(non_streaming: bool) -> String {
    let ms = if non_streaming {
        nonstreaming_timeout_ms_in(&process_env)
    } else {
        let ms = api_timeout_ms().unwrap_or(600_000);
        if ms > 0 { ms } else { SDK_TIMEOUT_CEILING_MS }
    };
    (ms / 1000).to_string()
}

pub(crate) fn nonstreaming_timeout_retries_in(get: &dyn Fn(&str) -> Option<String>, stream_outlasted_timeout: bool) -> Option<u32> {
    match crate::env_registry::env_int_in(get, "CLAUDE_CODE_NONSTREAMING_TIMEOUT_RETRIES") {
        Some(count) => Some(u32::try_from(count).unwrap_or(u32::MAX)),
        None => (watchdog_all_errors_in(get) && stream_outlasted_timeout).then_some(2),
    }
}

#[derive(Clone, Copy)]
pub(crate) struct Backoff {
    pub base_ms: u64,
    pub cap_ms: u64,
    pub retry_after_limit: Duration,
}

pub(crate) fn backoff_in(get: &dyn Fn(&str) -> Option<String>, overloaded: bool) -> Backoff {
    let plain = Backoff { base_ms: 500, cap_ms: 32_000, retry_after_limit: Duration::from_secs(60) };
    if !overloaded {
        return plain;
    }
    let base = crate::env_registry::env_int_in(get, "CLAUDE_CODE_OVERLOADED_RETRY_BASE_DELAY_MS");
    let cap = crate::env_registry::env_int_in(get, "CLAUDE_CODE_OVERLOADED_RETRY_MAX_DELAY_MS");
    Backoff {
        base_ms: base.map_or(plain.base_ms, |ms| ms as u64),
        cap_ms: cap.map_or(plain.cap_ms, |ms| ms as u64),
        retry_after_limit: cap.map_or(plain.retry_after_limit, |ms| plain.retry_after_limit.max(Duration::from_millis((ms as f64 * 1.25) as u64))),
    }
}

pub(crate) fn backoff(overloaded: bool) -> Backoff {
    backoff_in(&process_env, overloaded)
}

pub(crate) fn overload_wait_budget_in(get: &dyn Fn(&str) -> Option<String>, steady_heron: bool) -> Option<Duration> {
    let ms = crate::env_registry::env_int_in(get, "CLAUDE_CODE_OVERLOADED_RETRY_MAX_WAIT_MS")?;
    if get("CLAUDE_CODE_MAX_RETRIES").is_some() && crate::env_registry::env_int_in(get, "CLAUDE_CODE_MAX_RETRIES").is_some() {
        return None;
    }
    if tri_bool_in(get, "CLAUDE_CODE_RETRY_WATCHDOG") == Some(true) || !steady_heron {
        return None;
    }
    Some(Duration::from_millis(ms as u64))
}

pub(crate) fn overload_wait_budget() -> Option<Duration> {
    let steady = !matches!(crate::config::growthbook_feature("tengu_steady_heron"), Some(serde_json::Value::Bool(false)));
    overload_wait_budget_in(&process_env, steady)
}

#[derive(Debug, PartialEq)]
pub(crate) enum UsageWait {
    GiveUp,
    Wait(Duration),
}

pub(crate) struct UsageLimit {
    pub reset_ms: u64,
    pub overage_allowed: bool,
    pub reason_fetch_error: bool,
    pub max_wait_ms: Option<u64>,
    pub subagent_wait_ms: Option<u64>,
    pub spent_ms: u64,
    pub backoff_ms: u64,
}

pub(crate) fn usage_limit_wait(limit: &UsageLimit) -> UsageWait {
    let cap = limit.max_wait_ms.unwrap_or(u64::MAX).min(limit.subagent_wait_ms.unwrap_or(u64::MAX));
    let left = cap.saturating_sub(limit.spent_ms);
    if limit.reset_ms <= left {
        return UsageWait::Wait(Duration::from_millis(limit.reset_ms));
    }
    if left == 0 || (!limit.overage_allowed && !limit.reason_fetch_error) {
        return UsageWait::GiveUp;
    }
    UsageWait::Wait(Duration::from_millis(if limit.overage_allowed { left.min(limit.backoff_ms) } else { left }))
}

const SPEND_LIMIT_REASONS: [&str; 2] = ["org_spend_cap_reached", "org_level_disabled_until"];
const CREDIT_REASONS: [&str; 4] = ["org_spend_cap_reached", "org_level_disabled_until", "out_of_credits", "org_level_disabled"];
const ADMIN_REASONS: [&str; 8] = [
    "overage_not_provisioned", "member_level_disabled", "member_zero_credit_limit", "group_zero_credit_limit",
    "seat_tier_level_disabled", "seat_tier_zero_credit_limit", "seat_tier_unlimited_fallback_suppressed", "no_limits_configured",
];

pub(crate) fn terminal_429(message: &str, reason: Option<&str>, claim: Option<&str>, rejected: bool, end_at_admin_limit: bool) -> bool {
    if message.contains("service_spend_limit_reached") {
        return true;
    }
    let Some(reason) = reason.filter(|reason| !reason.is_empty()) else { return false };
    if SPEND_LIMIT_REASONS.contains(&reason) || (claim.is_none() && CREDIT_REASONS.contains(&reason)) {
        return true;
    }
    end_at_admin_limit && matches!(claim, None | Some("overage")) && rejected && (CREDIT_REASONS.contains(&reason) || ADMIN_REASONS.contains(&reason))
}

pub(crate) fn claim_is_model_limit(claim: &str) -> bool {
    matches!(claim, "seven_day_opus" | "seven_day_sonnet" | "seven_day_overage_included")
}

pub(crate) const OVERLOAD_WAIT_CAP_MS: u64 = 300_000;

pub(crate) fn stream_watchdog_in(get: &dyn Fn(&str) -> Option<String>) -> bool {
    tri_bool_in(get, "CLAUDE_ENABLE_STREAM_WATCHDOG").unwrap_or(true)
}

pub(crate) fn sse_idle_in(get: &dyn Fn(&str) -> Option<String>) -> Option<Duration> {
    if !stream_watchdog_in(get) {
        return None;
    }
    let configured = crate::env_registry::env_int_in(get, "CLAUDE_STREAM_IDLE_TIMEOUT_MS").unwrap_or(0);
    Some(Duration::from_millis(configured.max(300_000) as u64))
}

pub(crate) fn sse_idle() -> Option<Duration> {
    sse_idle_in(&process_env)
}

pub(crate) fn byte_idle_in(get: &dyn Fn(&str) -> Option<String>, flag_default_on: bool, first_party: bool, flag_ms: Option<i64>) -> Duration {
    let sse = crate::env_registry::env_int_in(get, "CLAUDE_STREAM_IDLE_TIMEOUT_MS");
    let mut ms = sse.unwrap_or(0).max(300_000);
    let explicit = crate::env_registry::env_int_in(get, "CLAUDE_BYTE_STREAM_IDLE_TIMEOUT_MS");
    if let Some(explicit) = explicit.filter(|&ms| ms > 0) {
        ms = explicit;
    } else if sse.is_none() && first_party {
        ms = flag_ms.filter(|&ms| ms > 0).unwrap_or(180_000);
    }
    let _ = flag_default_on;
    Duration::from_millis(ms.clamp(10_000, 1_800_000) as u64)
}

pub(crate) fn byte_watchdog_on(get: &dyn Fn(&str) -> Option<String>, flag_default_on: bool) -> bool {
    tri_bool_in(get, "CLAUDE_ENABLE_BYTE_WATCHDOG").unwrap_or(flag_default_on)
}

pub(crate) fn byte_idle(first_party_official: bool, bedrock: bool) -> Option<Duration> {
    let flag_on = !matches!(crate::config::growthbook_feature("tengu_stream_watchdog_default_on"), Some(serde_json::Value::Bool(false)));
    let env = &process_env;
    if !byte_watchdog_on(env, flag_on) {
        return None;
    }
    let covered = first_party_official || (bedrock && tri_bool_in(env, "CLAUDE_ENABLE_BYTE_WATCHDOG_BEDROCK") == Some(true));
    if !covered {
        return None;
    }
    let flag_ms = match crate::config::growthbook_feature("tengu_byte_stream_idle_timeout_ms") {
        Some(serde_json::Value::Number(number)) => number.as_i64(),
        _ => None,
    };
    Some(byte_idle_in(env, flag_on, first_party_official, flag_ms))
}

pub(crate) fn first_byte_ms_in(get: &dyn Fn(&str) -> Option<String>) -> Option<u64> {
    crate::env_registry::env_int_in(get, "CLAUDE_STREAM_FIRST_BYTE_TIMEOUT_MS").map(|ms| ms.clamp(10_000, 1_800_000) as u64)
}

pub(crate) fn first_byte_window(first_byte_ms: u64, body_len: usize, request_timeout_ms: i64) -> Option<Duration> {
    let upload = body_len.div_ceil(32_768) as u64 * 1000;
    let room = if request_timeout_ms <= 0 { u64::MAX } else { request_timeout_ms as u64 - 1000 };
    if room < 10_000 {
        return None;
    }
    Some(Duration::from_millis((first_byte_ms + upload).min(room)))
}

pub(crate) fn nonstreaming_fallback_disabled() -> bool {
    tri_bool("CLAUDE_CODE_DISABLE_NONSTREAMING_FALLBACK") == Some(true)
        || matches!(crate::config::growthbook_feature("tengu_disable_streaming_to_non_streaming_fallback"), Some(serde_json::Value::Bool(true)))
}

pub(crate) fn idle_error(partial: bool) -> &'static str {
    if partial {
        "Stream idle timeout - partial response received"
    } else {
        "Stream idle timeout - no chunks received"
    }
}

const GZIP_MIN_CHARS: usize = 4096;

pub(crate) struct GzipInputs<'a> {
    pub env: Option<bool>,
    pub chars: usize,
    pub host: Option<&'a str>,
    pub unix_socket: bool,
    pub proxied: bool,
    pub mtls: bool,
    pub custom_ca: bool,
    pub latched_off: bool,
}

pub(crate) fn gzip_wanted(input: &GzipInputs) -> bool {
    if input.host != Some("api.anthropic.com") || input.env == Some(false) || input.chars < GZIP_MIN_CHARS {
        return false;
    }
    if input.env == Some(true) {
        return !input.latched_off;
    }
    !(input.unix_socket || input.proxied || input.mtls || input.custom_ca || input.latched_off)
}

pub(crate) fn gzip_level() -> Option<u32> {
    let level = crate::env_registry::env_int("CLAUDE_CODE_GZIP_REQUEST_BODY_LEVEL").or_else(|| match crate::config::growthbook_feature("tengu_golden_popcorn") {
        Some(serde_json::Value::Number(number)) => number.as_i64(),
        _ => None,
    });
    level.filter(|level| (1..=9).contains(level)).map(|level| level as u32)
}

pub(crate) fn gzip(bytes: &[u8], level: Option<u32>) -> Vec<u8> {
    let compression = level.map_or_else(flate2::Compression::default, flate2::Compression::new);
    let mut encoder = flate2::write::GzEncoder::new(Vec::with_capacity(bytes.len() / 4 + 32), compression);
    let _ = encoder.write_all(bytes);
    encoder.finish().unwrap_or_default()
}

pub(crate) fn proxied_in(get: &dyn Fn(&str) -> Option<String>, host: &str) -> bool {
    let set = |names: &[&str]| names.iter().any(|name| get(name).is_some_and(|value| !value.trim().is_empty()));
    if !set(&["https_proxy", "HTTPS_PROXY", "CLAUDE_CODE_HTTPS_PROXY", "all_proxy", "ALL_PROXY"]) {
        return false;
    }
    let exempt = ["no_proxy", "NO_PROXY"].iter().find_map(|name| get(name)).unwrap_or_default();
    !exempt.split([',', ' ']).map(str::trim).filter(|entry| !entry.is_empty()).any(|entry| {
        let entry = entry.trim_start_matches("*.").trim_start_matches('.');
        entry == "*" || host == entry || host.ends_with(&format!(".{entry}"))
    })
}

pub(crate) fn identity_encoding_in(get: &dyn Fn(&str) -> Option<String>, url: &str, setting: Option<bool>, default_on: bool) -> bool {
    let Ok(url) = reqwest::Url::parse(url) else { return false };
    url.scheme() == "https"
        && get("ANTHROPIC_UNIX_SOCKET").is_none_or(|socket| socket.is_empty())
        && url.host_str().is_some_and(|host| proxied_in(get, host))
        && setting.unwrap_or(default_on)
}

pub(crate) fn identity_encoding(url: &str) -> bool {
    let default_on = crate::tips::provider() == "firstParty"
        && !crate::env_registry::env_bool("CLAUDE_CODE_REMOTE")
        && crate::config::growthbook_feature("tengu_velvety_duckling") == Some(serde_json::Value::Bool(true));
    identity_encoding_in(&|name| crate::runtime_env::var(name).ok(), url, crate::env_registry::env_tri("CLAUDE_CODE_DISABLE_RESPONSE_COMPRESSION"), default_on)
}

#[derive(Clone, Copy)]
pub(crate) enum BodyEncoding {
    Gzip(Option<u32>),
    Zstd,
}

fn request_encoding(get: crate::env_registry::Getter<'_>, gzip_level: impl FnOnce() -> Option<u32>) -> BodyEncoding {
    if crate::env_registry::env_tri_in(get, "CLAUDE_CODE_ZSTD_REQUEST_BODIES") == Some(true) {
        BodyEncoding::Zstd
    } else {
        BodyEncoding::Gzip(gzip_level())
    }
}

pub(crate) fn compression_plan(request: &reqwest::Request) -> Option<BodyEncoding> {
    if request.method() != reqwest::Method::POST || request.headers().contains_key(reqwest::header::CONTENT_ENCODING) {
        return None;
    }
    let env = crate::env_registry::env_tri("CLAUDE_CODE_GZIP_REQUEST_BODIES");
    if env == Some(false) {
        return None;
    }
    let host = request.url().host_str()?;
    if host != "api.anthropic.com" {
        return None;
    }
    let bytes = request.body().and_then(reqwest::Body::as_bytes)?;
    // `e.length` of the serialised string: UTF-16 code units.
    let chars = match std::str::from_utf8(bytes) {
        Ok(text) => text.encode_utf16().count(),
        Err(_) => bytes.len(),
    };
    let input = GzipInputs {
        env,
        chars,
        host: Some(host),
        unix_socket: crate::config::env_set("ANTHROPIC_UNIX_SOCKET"),
        proxied: proxied_in(&process_env, host),
        mtls: crate::config::env_set("CLAUDE_CODE_CLIENT_CERT") || crate::config::env_set("CLAUDE_CODE_CLIENT_KEY"),
        custom_ca: crate::config::env_set("NODE_EXTRA_CA_CERTS"),
        latched_off: false,
    };
    if !gzip_wanted(&input) {
        return None;
    }
    let latched_off = if env == Some(true) { gzip_latch().rejected_this_process } else { persisted_latch_off(now_ms()) };
    if latched_off {
        return None;
    }
    // Zstd chooses the codec; it doesn't opt a proxy or custom CA into compression.
    Some(request_encoding(&process_env, gzip_level))
}

const PAD_LENGTHS: u32 = 257;

pub(crate) fn pad(body: &[u8]) -> Vec<u8> {
    use ring::rand::SecureRandom;
    let random = ring::rand::SystemRandom::new();
    let length = loop {
        let mut word = [0u8; 4];
        if random.fill(&mut word).is_err() {
            break 0;
        }
        let value = u32::from_le_bytes(word);
        if value < u32::MAX - u32::MAX % PAD_LENGTHS {
            break value % PAD_LENGTHS;
        }
    } as usize;
    let mut bytes = vec![0u8; length];
    let _ = random.fill(&mut bytes);
    let mut out = Vec::with_capacity(body.len() + 1 + length);
    out.extend_from_slice(body);
    out.push(b'\n');
    out.extend(bytes.iter().map(|byte| if *byte >= 0x80 { b'\t' } else { b' ' }));
    out
}

pub(crate) fn compress_body(request: &mut reqwest::Request, encoding: BodyEncoding) -> bool {
    let Some(bytes) = request.body().and_then(reqwest::Body::as_bytes) else { return false };
    let (name, compressed) = match encoding {
        BodyEncoding::Gzip(level) => ("gzip", gzip(bytes, level)),
        BodyEncoding::Zstd => match zstd::bulk::compress(bytes, 0) {
            Ok(data) => ("zstd", data),
            Err(_) => return false,
        },
    };
    request.headers_mut().insert(reqwest::header::CONTENT_ENCODING, reqwest::header::HeaderValue::from_static(name));
    request.headers_mut().remove(reqwest::header::CONTENT_LENGTH);
    *request.body_mut() = Some(reqwest::Body::from(compressed));
    true
}

const GZIP_LATCH_MS: f64 = 604_800_000.0;
const GZIP_LATCH_KEY: &str = "gzipRequestBodiesLatchedOff";
const REFUSAL_HEADER: &str = "x-frame-refusal";
const BODY_NOT_JSON: &str = "body_not_json";
const NOT_JSON_MESSAGES: [&str; 2] = ["The request body is not valid JSON", "Failed to parse request: could not parse request body as JSON"];
const REFUSAL_BODY_BYTES: usize = 8192;

#[derive(Default)]
struct GzipLatch {
    latched_off: bool,
    rejected_this_process: bool,
    persisted_checked: bool,
    persisted_in_effect: bool,
}

static GZIP_LATCH: std::sync::Mutex<GzipLatch> =
    std::sync::Mutex::new(GzipLatch { latched_off: false, rejected_this_process: false, persisted_checked: false, persisted_in_effect: false });

fn gzip_latch() -> std::sync::MutexGuard<'static, GzipLatch> {
    GZIP_LATCH.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

use crate::util::now_ms_f64 as now_ms;

fn stored_latch_at(stored: &serde_json::Value) -> Option<f64> {
    let object = stored.as_object()?;
    object.get("status").filter(|status| status.is_number())?;
    object.get("latchedAt").and_then(serde_json::Value::as_f64).filter(|at| at.is_finite())
}

#[derive(Debug, PartialEq)]
enum StoredLatch {
    Absent,
    InEffect,
    Clear(Option<f64>),
}

fn stored_latch(stored: Option<&serde_json::Value>, now_ms: f64) -> StoredLatch {
    let Some(stored) = stored else { return StoredLatch::Absent };
    let Some(at) = stored_latch_at(stored) else { return StoredLatch::Clear(None) };
    let age = now_ms - at;
    if (0.0..GZIP_LATCH_MS).contains(&age) {
        StoredLatch::InEffect
    } else {
        StoredLatch::Clear(Some(at))
    }
}

fn clear_stored_latch(at: Option<f64>) {
    let _ = crate::config::transact_global(|root| {
        if let Some(object) = root.as_object_mut() {
            let stale = match object.get(GZIP_LATCH_KEY) {
                None => false,
                Some(stored) => stored_latch_at(stored).map_or(true, |stored_at| Some(stored_at) == at),
            };
            if stale {
                object.shift_remove(GZIP_LATCH_KEY);
            }
        }
        Ok(())
    });
}

fn persisted_latch_off(now_ms: f64) -> bool {
    let mut latch = gzip_latch();
    if latch.latched_off {
        return true;
    }
    if latch.persisted_checked {
        return false;
    }
    latch.persisted_checked = true;
    match stored_latch(crate::config::read_global_root().get(GZIP_LATCH_KEY), now_ms) {
        StoredLatch::Absent => false,
        StoredLatch::InEffect => {
            latch.latched_off = true;
            latch.persisted_in_effect = true;
            true
        }
        StoredLatch::Clear(at) => {
            drop(latch);
            clear_stored_latch(at);
            false
        }
    }
}

fn latch_gzip_off(persist: bool, status: u16) -> &'static str {
    let mut latch = gzip_latch();
    latch.latched_off = true;
    latch.rejected_this_process = true;
    latch.persisted_checked = true;
    if persist && !latch.persisted_in_effect && crate::env_registry::env_tri("CLAUDE_CODE_GZIP_REQUEST_BODIES") != Some(true) {
        latch.persisted_in_effect = true;
        let entry = serde_json::json!({ "latchedAt": now_ms() as i64, "status": status });
        let _ = crate::config::transact_global(|root| {
            if let Some(object) = root.as_object_mut() {
                object.insert(GZIP_LATCH_KEY.to_string(), entry);
            }
            Ok(())
        });
    }
    if latch.persisted_in_effect { "persisted" } else { "process" }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum GzipRefusal {
    NonAnthropicRejection,
    InvalidJsonAtOrigin,
}

impl GzipRefusal {
    fn as_str(self) -> &'static str {
        match self {
            Self::NonAnthropicRejection => "non_anthropic_rejection",
            Self::InvalidJsonAtOrigin => "invalid_json_at_origin",
        }
    }
}

fn answered_by_anthropic(headers: &reqwest::header::HeaderMap) -> bool {
    let request_id = headers.get("request-id").and_then(|value| value.to_str().ok());
    request_id.is_some_and(|id| id.starts_with("req_")) || headers.contains_key("cf-ray")
}

fn says_body_not_json(body: &[u8]) -> bool {
    let text = String::from_utf8_lossy(&body[..body.len().min(REFUSAL_BODY_BYTES)]);
    let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) else { return false };
    let error = value.get("error");
    let message = error.and_then(|error| error.get("message")).and_then(serde_json::Value::as_str);
    value.get("type").and_then(serde_json::Value::as_str) == Some("error")
        && error.and_then(|error| error.get("type")).is_some_and(serde_json::Value::is_string)
        && message.is_some_and(|message| NOT_JSON_MESSAGES.iter().any(|prefix| message.starts_with(prefix)))
}

pub(crate) fn gzip_refusal(status: u16, headers: &reqwest::header::HeaderMap, body: Option<&[u8]>) -> Option<GzipRefusal> {
    if !matches!(status, 400 | 403 | 415) {
        return None;
    }
    if !answered_by_anthropic(headers) {
        return Some(GzipRefusal::NonAnthropicRejection);
    }
    let header_says = headers.get(REFUSAL_HEADER).and_then(|value| value.to_str().ok()) == Some(BODY_NOT_JSON);
    (status == 400 && (header_says || body.is_some_and(says_body_not_json))).then_some(GzipRefusal::InvalidJsonAtOrigin)
}

async fn refusal_of(response: reqwest::Response) -> (reqwest::Response, Option<GzipRefusal>) {
    let status = response.status().as_u16();
    let needs_body = status == 400
        && answered_by_anthropic(response.headers())
        && response.headers().get(REFUSAL_HEADER).and_then(|value| value.to_str().ok()) != Some(BODY_NOT_JSON);
    if !needs_body {
        let verdict = gzip_refusal(status, response.headers(), None);
        return (response, verdict);
    }
    let (version, mut headers) = (response.version(), response.headers().clone());
    let (body, verdict) = match crate::util::bounded_body(response, REFUSAL_BODY_BYTES).await {
        Ok(body) => {
            let verdict = gzip_refusal(status, &headers, Some(&body));
            (body, verdict)
        }
        Err(error) => {
            // A partial JSON prefix is not evidence that the request is safe to replay.
            headers.remove(http::header::CONTENT_LENGTH);
            headers.remove(http::header::CONTENT_ENCODING);
            headers.remove(http::header::TRANSFER_ENCODING);
            headers.insert(http::header::CONTENT_TYPE, http::HeaderValue::from_static("text/plain"));
            (error.to_string().into_bytes(), None)
        }
    };
    let mut rebuilt = http::Response::new(body);
    *rebuilt.status_mut() = http::StatusCode::from_u16(status).unwrap_or(http::StatusCode::BAD_REQUEST);
    *rebuilt.version_mut() = version;
    *rebuilt.headers_mut() = headers;
    (reqwest::Response::from(rebuilt), verdict)
}

pub(crate) async fn send_encoded<F, Fut>(mut request: reqwest::Request, send: F) -> reqwest::Result<reqwest::Response>
where
    F: Fn(reqwest::Request) -> Fut,
    Fut: Future<Output = reqwest::Result<reqwest::Response>>,
{
    let Some(encoding) = compression_plan(&request) else { return send(request).await };
    let Some(identity) = request.try_clone() else { return send(request).await };
    let Some(bytes) = request.body().and_then(reqwest::Body::as_bytes) else { return send(request).await };
    *request.body_mut() = Some(reqwest::Body::from(pad(bytes)));
    if !compress_body(&mut request, encoding) {
        return send(identity).await;
    }
    let first = send(request).await?;
    resend_refused(first, || send(identity)).await
}

pub(crate) async fn resend_refused<F, Fut>(first: reqwest::Response, resend: F) -> reqwest::Result<reqwest::Response>
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = reqwest::Result<reqwest::Response>>,
{
    if first.status().is_success() {
        return Ok(first);
    }
    let (first, refusal) = refusal_of(first).await;
    let Some(refusal) = refusal else { return Ok(first) };
    let status = first.status().as_u16();
    drop(first);
    latch_gzip_off(false, status);
    let log = |outcome: &str, retry_status: Option<u16>, latched: &str| {
        let retry_status = retry_status.map(|code| format!(" status={code}")).unwrap_or_default();
        crate::skills::debug_log_at(
            "warn",
            &format!(
                "[API REQUEST] gzip request body rejected (rollout=api status={status} kind={}); re-sent uncompressed \u{2192} {outcome}{retry_status}; gzip latched off: {latched}",
                refusal.as_str()
            ),
        );
    };
    let resent = match resend().await {
        Ok(resent) => resent,
        Err(error) => {
            log("network_error", None, latch_gzip_off(false, status));
            return Err(error);
        }
    };
    let (resent, again) = refusal_of(resent).await;
    let outcome = if again.is_some() {
        "same_rejection"
    } else if resent.headers().get("request-id").and_then(|value| value.to_str().ok()).is_some_and(|id| id.starts_with("req_")) {
        "api_response"
    } else {
        "not_api_response"
    };
    let latched = latch_gzip_off(refusal == GzipRefusal::NonAnthropicRejection && outcome == "api_response", status);
    log(outcome, Some(resent.status().as_u16()), latched);
    Ok(resent)
}

pub(crate) fn client_identity_pem() -> Option<zeroize::Zeroizing<Vec<u8>>> {
    use zeroize::Zeroizing;
    let cert_path = crate::runtime_env::var("CLAUDE_CODE_CLIENT_CERT").ok()?;
    let mut pem = Zeroizing::new(std::fs::read(cert_path).ok()?);
    let key = crate::runtime_env::var("CLAUDE_CODE_CLIENT_KEY").ok().filter(|path| !path.is_empty())
        .and_then(|path| std::fs::read(path).ok()).map(Zeroizing::new);
    if let Some(key) = key {
        let opened;
        let bytes = match std::str::from_utf8(&key) {
            Ok(text) if text.contains("BEGIN ENCRYPTED PRIVATE KEY") => {
                let passphrase = Zeroizing::new(crate::runtime_env::var("CLAUDE_CODE_CLIENT_KEY_PASSPHRASE").ok()?);
                opened = crate::pkcs8_decrypt::decrypt_pem(text, &passphrase)?;
                opened.as_bytes()
            }
            _ => key.as_slice(),
        };
        if pem.last().is_some_and(|byte| *byte != b'\n') {
            pem.push(b'\n');
        }
        pem.extend_from_slice(bytes);
    }
    Some(pem)
}

const PROXY_NAMES: [&str; 4] = ["https_proxy", "HTTPS_PROXY", "http_proxy", "HTTP_PROXY"];

fn mask_proxy_login(value: &str) -> String {
    static LOGIN: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r"(?is)^([a-z][a-z0-9+.-]*://)?.*(@|%40)").unwrap());
    let clean: String = value.chars().filter(|ch| !ch.is_control()).collect();
    LOGIN.replacen(&clean, 1, "${1}***${2}").into_owned()
}

fn invalid_proxy_message(name: &str, value: &str) -> String {
    let clean: String = value.chars().filter(|ch| !ch.is_control()).collect();
    let shown = mask_proxy_login(&clean);
    let encode = if shown == clean { "" } else { "A /, ?, #, or \\ in the user name or password must be percent-encoded. " };
    format!(
        "Invalid proxy URL in {name}: \"{shown}\" cannot be parsed as a URL. Proxy settings must be a complete URL including the scheme, e.g. \"http://proxy.example.com:8080\". {encode}Fix or unset {name} and restart Claude Code."
    )
}

fn invalid_proxy_in(get: &dyn Fn(&str) -> Option<String>) -> Option<(&'static str, String)> {
    let (name, value) = PROXY_NAMES.iter().find_map(|name| get(name).filter(|value| !value.is_empty()).map(|value| (*name, value)))?;
    let usable = reqwest::Url::parse(&value).is_ok_and(|url| url.host_str().is_some_and(|host| !host.is_empty()));
    (!usable).then_some((name, value))
}

pub(crate) fn report_invalid_proxy() {
    static REPORTED: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());
    let Some((name, value)) = invalid_proxy_in(&|name| crate::runtime_env::var(name).ok()) else { return };
    let key = format!("{name}={value}");
    let mut reported = REPORTED.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    if !reported.contains(&key) {
        reported.push(key);
        eprintln!("{}", invalid_proxy_message(name, &value));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env<'a>(pairs: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
        move |name| pairs.iter().find(|(key, _)| *key == name).map(|(_, value)| value.to_string())
    }

    #[test]
    fn max_retries_defaults_to_ten_and_clamps_to_fifteen() {
        assert_eq!(max_retries_in(&env(&[])), 10);
        assert_eq!(max_retries_in(&env(&[("CLAUDE_CODE_MAX_RETRIES", "0")])), 0);
        assert_eq!(max_retries_in(&env(&[("CLAUDE_CODE_MAX_RETRIES", "3")])), 3);
        assert_eq!(max_retries_in(&env(&[("CLAUDE_CODE_MAX_RETRIES", "99")])), 15);
        assert_eq!(max_retries_in(&env(&[("CLAUDE_CODE_MAX_RETRIES", "-1")])), 10);
        assert_eq!(max_retries_in(&env(&[("CLAUDE_CODE_MAX_RETRIES", "many")])), 10);
    }

    #[test]
    fn a_plain_request_times_out_on_its_own_limit_and_caps_its_resends() {
        assert_eq!(nonstreaming_timeout_ms_in(&env(&[])), 300_000);
        assert_eq!(nonstreaming_timeout_ms_in(&env(&[("CLAUDE_CODE_REMOTE", "1")])), 120_000);
        assert_eq!(nonstreaming_timeout_ms_in(&env(&[("CLAUDE_CODE_REMOTE", "1"), ("API_TIMEOUT_MS", "45000")])), 45_000);
        assert_eq!(nonstreaming_timeout_ms_in(&env(&[("API_TIMEOUT_MS", "0")])), 300_000);
        assert_eq!(nonstreaming_timeout_retries_in(&env(&[]), true), None);
        assert_eq!(nonstreaming_timeout_retries_in(&env(&[("CLAUDE_CODE_NONSTREAMING_TIMEOUT_RETRIES", "0")]), false), Some(0));
        let watchdog = [("CLAUDE_CODE_RETRY_WATCHDOG", "1")];
        assert_eq!(nonstreaming_timeout_retries_in(&env(&watchdog), true), Some(2));
        assert_eq!(nonstreaming_timeout_retries_in(&env(&watchdog), false), None);
        let capacity = [watchdog[0], ("CLAUDE_CODE_RETRY_WATCHDOG_SCOPE", "capacity")];
        assert_eq!(nonstreaming_timeout_retries_in(&env(&capacity), true), None);
    }

    #[test]
    fn an_unparseable_proxy_is_named_with_its_login_masked() {
        assert_eq!(invalid_proxy_in(&env(&[("HTTPS_PROXY", "http://proxy:8080")])), None);
        assert_eq!(invalid_proxy_in(&env(&[("https_proxy", ""), ("HTTPS_PROXY", "proxy:8080")])), Some(("HTTPS_PROXY", "proxy:8080".into())));
        assert_eq!(
            invalid_proxy_message("HTTPS_PROXY", "proxy:8080"),
            "Invalid proxy URL in HTTPS_PROXY: \"proxy:8080\" cannot be parsed as a URL. Proxy settings must be a complete URL including the scheme, e.g. \"http://proxy.example.com:8080\". Fix or unset HTTPS_PROXY and restart Claude Code."
        );
        assert_eq!(
            invalid_proxy_message("http_proxy", "http://us/er:p@ss@proxy:80"),
            "Invalid proxy URL in http_proxy: \"http://***@proxy:80\" cannot be parsed as a URL. Proxy settings must be a complete URL including the scheme, e.g. \"http://proxy.example.com:8080\". A /, ?, #, or \\ in the user name or password must be percent-encoded. Fix or unset http_proxy and restart Claude Code."
        );
    }

    #[test]
    fn overloaded_backoff_reads_its_bounds_only_inside_the_schema_range() {
        let plain = backoff_in(&env(&[("CLAUDE_CODE_OVERLOADED_RETRY_BASE_DELAY_MS", "800")]), false);
        assert_eq!((plain.base_ms, plain.cap_ms), (500, 32_000));
        let tuned = backoff_in(&env(&[("CLAUDE_CODE_OVERLOADED_RETRY_BASE_DELAY_MS", "800"), ("CLAUDE_CODE_OVERLOADED_RETRY_MAX_DELAY_MS", "120000")]), true);
        assert_eq!((tuned.base_ms, tuned.cap_ms), (800, 120_000));
        assert_eq!(tuned.retry_after_limit, Duration::from_millis(150_000));
        let out_of_range = backoff_in(&env(&[("CLAUDE_CODE_OVERLOADED_RETRY_BASE_DELAY_MS", "100"), ("CLAUDE_CODE_OVERLOADED_RETRY_MAX_DELAY_MS", "10")]), true);
        assert_eq!((out_of_range.base_ms, out_of_range.cap_ms), (500, 32_000));
        assert_eq!(out_of_range.retry_after_limit, Duration::from_secs(60));
    }

    #[test]
    fn the_retry_watchdog_raises_the_budget_and_lifts_the_clamp() {
        let on = [("CLAUDE_CODE_RETRY_WATCHDOG", "1")];
        assert_eq!(max_retries_in(&env(&on)), 300);
        assert_eq!(max_retries_in(&env(&[on[0], ("CLAUDE_CODE_MAX_RETRIES", "99")])), 99);
        assert_eq!(max_retries_in(&env(&[on[0], ("CLAUDE_CODE_RETRY_WATCHDOG_SCOPE", "capacity")])), 10);
        assert!(retry_watchdog_in(&env(&on)));
        assert!(!watchdog_all_errors_in(&env(&[on[0], ("CLAUDE_CODE_RETRY_WATCHDOG_SCOPE", "capacity")])));
        assert_eq!(watchdog_budget_in(&env(&on)), Duration::from_millis(86_400_000));
        assert_eq!(watchdog_budget_in(&env(&[on[0], ("CLAUDE_CODE_RETRY_WATCHDOG_MAX_WAIT_MS", "5000")])), Duration::from_millis(5000));
    }

    #[test]
    fn a_rejected_usage_limit_waits_for_its_reset_within_the_configured_wait() {
        let base = UsageLimit { reset_ms: 60_000, overage_allowed: false, reason_fetch_error: false, max_wait_ms: None, subagent_wait_ms: None, spent_ms: 0, backoff_ms: 2_000 };
        assert_eq!(usage_limit_wait(&base), UsageWait::Wait(Duration::from_secs(60)));
        let capped = UsageLimit { max_wait_ms: Some(30_000), ..base };
        assert_eq!(usage_limit_wait(&capped), UsageWait::GiveUp);
        let allowed = UsageLimit { max_wait_ms: Some(30_000), overage_allowed: true, ..capped };
        assert_eq!(usage_limit_wait(&allowed), UsageWait::Wait(Duration::from_secs(2)));
        let unfetched = UsageLimit { max_wait_ms: Some(30_000), reason_fetch_error: true, overage_allowed: false, ..allowed };
        assert_eq!(usage_limit_wait(&unfetched), UsageWait::Wait(Duration::from_secs(30)));
        let spent = UsageLimit { max_wait_ms: Some(30_000), spent_ms: 30_000, reason_fetch_error: true, ..unfetched };
        assert_eq!(usage_limit_wait(&spent), UsageWait::GiveUp);
        let model = UsageLimit { max_wait_ms: Some(120_000), subagent_wait_ms: Some(10_000), reset_ms: 20_000, overage_allowed: false, reason_fetch_error: false, spent_ms: 0, backoff_ms: 500 };
        assert_eq!(usage_limit_wait(&model), UsageWait::GiveUp);
    }

    #[test]
    fn spend_limits_end_the_watchdog_and_admin_limits_only_when_asked() {
        assert!(terminal_429("service_spend_limit_reached", None, None, true, false));
        assert!(terminal_429("x", Some("org_spend_cap_reached"), Some("five_hour"), true, false));
        assert!(terminal_429("x", Some("out_of_credits"), None, true, false));
        assert!(!terminal_429("x", Some("out_of_credits"), Some("five_hour"), true, false));
        assert!(!terminal_429("x", Some("member_level_disabled"), None, true, false));
        assert!(terminal_429("x", Some("member_level_disabled"), None, true, true));
        assert!(!terminal_429("x", Some("member_level_disabled"), Some("five_hour"), true, true));
        assert!(!terminal_429("x", Some("member_level_disabled"), Some("overage"), false, true));
        assert!(claim_is_model_limit("seven_day_opus"));
        assert!(!claim_is_model_limit("five_hour"));
    }

    #[test]
    fn overload_wait_budget_yields_to_an_explicit_retry_budget() {
        let budget = [("CLAUDE_CODE_OVERLOADED_RETRY_MAX_WAIT_MS", "600000")];
        assert_eq!(overload_wait_budget_in(&env(&budget), true), Some(Duration::from_millis(600_000)));
        assert_eq!(overload_wait_budget_in(&env(&budget), false), None);
        assert_eq!(overload_wait_budget_in(&env(&[budget[0], ("CLAUDE_CODE_MAX_RETRIES", "2")]), true), None);
        assert_eq!(overload_wait_budget_in(&env(&[("CLAUDE_CODE_OVERLOADED_RETRY_MAX_WAIT_MS", "1000")]), true), None);
    }

    #[test]
    fn stream_idle_limit_never_drops_below_five_minutes() {
        assert_eq!(sse_idle_in(&env(&[])), Some(Duration::from_secs(300)));
        assert_eq!(sse_idle_in(&env(&[("CLAUDE_STREAM_IDLE_TIMEOUT_MS", "20000")])), Some(Duration::from_secs(300)));
        assert_eq!(sse_idle_in(&env(&[("CLAUDE_STREAM_IDLE_TIMEOUT_MS", "900000")])), Some(Duration::from_secs(900)));
        assert_eq!(sse_idle_in(&env(&[("CLAUDE_ENABLE_STREAM_WATCHDOG", "0")])), None);
    }

    #[test]
    fn byte_idle_limit_follows_the_bundle_clamps() {
        let none = env(&[]);
        assert_eq!(byte_idle_in(&none, true, true, None), Duration::from_secs(180));
        assert_eq!(byte_idle_in(&none, true, true, Some(60_000)), Duration::from_secs(60));
        assert_eq!(byte_idle_in(&none, true, false, None), Duration::from_secs(300));
        assert_eq!(byte_idle_in(&env(&[("CLAUDE_BYTE_STREAM_IDLE_TIMEOUT_MS", "2000")]), true, true, None), Duration::from_secs(10));
        assert_eq!(byte_idle_in(&env(&[("CLAUDE_BYTE_STREAM_IDLE_TIMEOUT_MS", "99999999")]), true, true, None), Duration::from_secs(1800));
        assert_eq!(byte_idle_in(&env(&[("CLAUDE_STREAM_IDLE_TIMEOUT_MS", "600000")]), true, true, None), Duration::from_secs(600));
    }

    #[test]
    fn first_byte_window_adds_upload_time_and_stays_under_the_request_timeout() {
        assert_eq!(first_byte_window(30_000, 100_000, 600_000), Some(Duration::from_millis(34_000)));
        assert_eq!(first_byte_window(30_000, 100_000, 20_000), Some(Duration::from_millis(19_000)));
        assert_eq!(first_byte_window(30_000, 100_000, 5_000), None);
        assert_eq!(first_byte_window(30_000, 1, 0), Some(Duration::from_millis(31_000)));
    }

    fn gzip_input(chars: usize) -> GzipInputs<'static> {
        GzipInputs { env: None, chars, host: Some("api.anthropic.com"), unix_socket: false, proxied: false, mtls: false, custom_ca: false, latched_off: false }
    }

    #[test]
    fn gzip_is_on_by_default_for_the_first_party_host_above_the_size_floor() {
        assert!(gzip_wanted(&gzip_input(4096)));
        assert!(!gzip_wanted(&gzip_input(4095)));
        assert!(!gzip_wanted(&GzipInputs { host: Some("localhost"), ..gzip_input(9000) }));
        assert!(!gzip_wanted(&GzipInputs { env: Some(false), ..gzip_input(9000) }));
        for blocked in [
            GzipInputs { unix_socket: true, ..gzip_input(9000) },
            GzipInputs { proxied: true, ..gzip_input(9000) },
            GzipInputs { mtls: true, ..gzip_input(9000) },
            GzipInputs { custom_ca: true, ..gzip_input(9000) },
            GzipInputs { latched_off: true, ..gzip_input(9000) },
        ] {
            assert!(!gzip_wanted(&blocked));
        }
        assert!(gzip_wanted(&GzipInputs { env: Some(true), proxied: true, mtls: true, ..gzip_input(9000) }));
        assert!(!gzip_wanted(&GzipInputs { env: Some(true), latched_off: true, ..gzip_input(9000) }));
    }

    #[test]
    fn gzip_round_trips() {
        use std::io::Read;
        let body = "x".repeat(10_000).into_bytes();
        let packed = gzip(&body, Some(6));
        assert!(packed.len() < 200);
        let mut out = Vec::new();
        flate2::read::GzDecoder::new(&packed[..]).read_to_end(&mut out).unwrap();
        assert_eq!(out, body);
    }

    #[test]
    fn a_gzipped_body_is_padded_with_random_white_space() {
        use std::io::Read;
        let body = br#"{"model":"claude"}"#;
        let mut lengths = std::collections::BTreeSet::new();
        for _ in 0..64 {
            let padded = pad(body);
            assert!(padded.starts_with(body));
            assert_eq!(padded[body.len()], b'\n');
            let run = &padded[body.len() + 1..];
            assert!(run.len() <= 256);
            assert!(run.iter().all(|byte| matches!(byte, b' ' | b'\t')));
            assert!(serde_json::from_slice::<serde_json::Value>(&padded).is_ok());
            lengths.insert(run.len());
        }
        assert!(lengths.len() > 1);
        let mut request = reqwest::Request::new(reqwest::Method::POST, "https://api.anthropic.com/v1/messages".parse().unwrap());
        *request.body_mut() = Some(reqwest::Body::from(pad(body)));
        compress_body(&mut request, BodyEncoding::Gzip(Some(6)));
        assert_eq!(request.headers().get("content-encoding").unwrap(), "gzip");
        let mut out = Vec::new();
        flate2::read::GzDecoder::new(request.body().and_then(reqwest::Body::as_bytes).unwrap()).read_to_end(&mut out).unwrap();
        assert!(out.starts_with(body) && out[body.len()] == b'\n');
    }

    #[test]
    fn zstd_selects_the_request_codec_only_when_enabled() {
        for value in ["0", "no", "invalid"] {
            assert!(matches!(request_encoding(&env(&[("CLAUDE_CODE_ZSTD_REQUEST_BODIES", value)]), || Some(6)), BodyEncoding::Gzip(Some(6))));
        }
        assert!(matches!(request_encoding(&env(&[("CLAUDE_CODE_ZSTD_REQUEST_BODIES", "1")]), || None), BodyEncoding::Zstd));
    }

    #[test]
    fn zstd_preserves_the_padded_payload_and_replaces_the_original_length() {
        let mut request = reqwest::Request::new(reqwest::Method::POST, "https://api.anthropic.com/v1/messages".parse().unwrap());
        let body = pad(br#"{"model":"claude"}"#);
        request.headers_mut().insert(reqwest::header::CONTENT_LENGTH, body.len().into());
        *request.body_mut() = Some(reqwest::Body::from(body.clone()));
        assert!(compress_body(&mut request, BodyEncoding::Zstd));
        assert_eq!(request.headers()["content-encoding"], "zstd");
        assert!(!request.headers().contains_key("content-length"));
        let encoded = request.body().and_then(reqwest::Body::as_bytes).unwrap();
        assert_eq!(zstd::bulk::decompress(encoded, body.len()).unwrap(), body);
    }

    #[tokio::test]
    async fn refusal_detection_never_replays_an_oversized_json_prefix() {
        let mut body = br#"{"type":"error","error":{"type":"invalid_request_error","message":"The request body is not valid JSON"}}"#.to_vec();
        body.resize(REFUSAL_BODY_BYTES, b' ');
        let response = |bytes: Vec<u8>| {
            reqwest::Response::from(http::Response::builder().status(400).header("request-id", "req_test")
                .header("content-length", bytes.len()).body(bytes).unwrap())
        };
        let (original, verdict) = refusal_of(response(body.clone())).await;
        assert_eq!(verdict, Some(GzipRefusal::InvalidJsonAtOrigin));
        assert_eq!(&original.bytes().await.unwrap()[..], &body);
        body.push(b'x');
        let (rejected, verdict) = refusal_of(response(body)).await;
        assert_eq!(verdict, None);
        assert_eq!(rejected.status(), 400);
        assert_eq!(rejected.headers()["request-id"], "req_test");
        assert!(!rejected.headers().contains_key("content-length"));
        assert!(rejected.text().await.unwrap().contains("exceeds"));
    }

    #[test]
    fn refused_gzip_bodies_are_told_apart_from_api_errors() {
        let headers = |pairs: &[(&'static str, &'static str)]| {
            let mut map = reqwest::header::HeaderMap::new();
            for (name, value) in pairs {
                map.insert(*name, reqwest::header::HeaderValue::from_static(value));
            }
            map
        };
        let api = headers(&[("request-id", "req_011")]);
        assert_eq!(gzip_refusal(415, &headers(&[]), None), Some(GzipRefusal::NonAnthropicRejection));
        assert_eq!(gzip_refusal(403, &headers(&[("request-id", "abc")]), None), Some(GzipRefusal::NonAnthropicRejection));
        assert_eq!(gzip_refusal(400, &headers(&[("cf-ray", "x"), ("x-frame-refusal", "body_not_json")]), None), Some(GzipRefusal::InvalidJsonAtOrigin));
        let not_json = br#"{"type":"error","error":{"type":"invalid_request_error","message":"The request body is not valid JSON: line 1"}}"#;
        assert_eq!(gzip_refusal(400, &api, Some(not_json)), Some(GzipRefusal::InvalidJsonAtOrigin));
        let other = br#"{"type":"error","error":{"type":"invalid_request_error","message":"max_tokens: too large"}}"#;
        assert_eq!(gzip_refusal(400, &api, Some(other)), None);
        assert_eq!(gzip_refusal(403, &api, None), None);
        assert_eq!(gzip_refusal(500, &headers(&[]), None), None);
    }

    #[test]
    fn a_persisted_gzip_refusal_holds_for_seven_days() {
        let latch = serde_json::json!({"latchedAt": 1_000_000.0, "status": 415});
        assert_eq!(stored_latch(None, 2_000_000.0), StoredLatch::Absent);
        assert_eq!(stored_latch(Some(&latch), 1_000_000.0 + 604_799_999.0), StoredLatch::InEffect);
        assert_eq!(stored_latch(Some(&latch), 1_000_000.0 + 604_800_000.0), StoredLatch::Clear(Some(1_000_000.0)));
        assert_eq!(stored_latch(Some(&latch), 999_999.0), StoredLatch::Clear(Some(1_000_000.0)));
        assert_eq!(stored_latch(Some(&serde_json::json!({"latchedAt": 5})), 6.0), StoredLatch::Clear(None));
        assert_eq!(stored_latch(Some(&serde_json::Value::Null), 6.0), StoredLatch::Clear(None));
    }

    #[test]
    fn proxy_detection_honours_no_proxy() {
        assert!(proxied_in(&env(&[("HTTPS_PROXY", "http://p:3128")]), "api.anthropic.com"));
        assert!(!proxied_in(&env(&[]), "api.anthropic.com"));
        assert!(!proxied_in(&env(&[("HTTPS_PROXY", "http://p:3128"), ("NO_PROXY", "anthropic.com")]), "api.anthropic.com"));
        assert!(!proxied_in(&env(&[("HTTPS_PROXY", "http://p:3128"), ("no_proxy", "*")]), "api.anthropic.com"));
        assert!(proxied_in(&env(&[("HTTPS_PROXY", "http://p:3128"), ("NO_PROXY", "example.com")]), "api.anthropic.com"));
    }

    #[test]
    fn response_compression_is_turned_off_only_behind_a_proxy() {
        let proxy = env(&[("HTTPS_PROXY", "http://p:3128")]);
        assert!(identity_encoding_in(&proxy, "https://api.anthropic.com", Some(true), false));
        assert!(!identity_encoding_in(&proxy, "https://api.anthropic.com", Some(false), true));
        assert!(identity_encoding_in(&proxy, "https://api.anthropic.com", None, true));
        assert!(!identity_encoding_in(&proxy, "https://api.anthropic.com", None, false));
        assert!(!identity_encoding_in(&proxy, "http://gw.local:8080", Some(true), false));
        assert!(!identity_encoding_in(&env(&[]), "https://api.anthropic.com", Some(true), false));
        assert!(!identity_encoding_in(&env(&[("HTTPS_PROXY", "http://p:3128"), ("NO_PROXY", "anthropic.com")]), "https://api.anthropic.com", Some(true), false));
        assert!(!identity_encoding_in(&env(&[("HTTPS_PROXY", "http://p:3128"), ("ANTHROPIC_UNIX_SOCKET", "/tmp/s")]), "https://api.anthropic.com", Some(true), false));
    }
}
