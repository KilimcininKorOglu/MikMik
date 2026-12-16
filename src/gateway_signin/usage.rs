use std::time::Duration;

use futures_util::future::{BoxFuture, FutureExt, Shared};
use serde_json::{json, Map, Value};
use sha2::Digest;

use crate::account_commands::{money_as, MoneyStyle};

const STALE_MS: i64 = 300_000;
const TIMEOUT_MS: u64 = 5000;
pub(crate) const PERIODS: [&str; 3] = ["daily", "weekly", "monthly"];

pub(crate) fn period_words(period: &str) -> &'static str {
    match period {
        "daily" => "today",
        "weekly" => "this week",
        _ => "this month",
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Spend {
    Unlimited { currency: String, daily: f64, weekly: f64, monthly: f64 },
    Limited { used: f64, limit: f64, currency: String, utilization: f64, resets_at: Option<String>, period: Option<&'static str> },
}

fn number(value: Option<&Value>) -> Option<f64> {
    value?.as_f64().filter(|n| *n >= 0.0)
}

pub(crate) fn parse(body: &Value) -> Option<Spend> {
    let extra = body.get("extra_usage")?.as_object()?;
    let nullable = |key: &str| -> Option<Option<f64>> {
        match extra.get(key)? {
            Value::Null => Some(None),
            value => number(Some(value)).map(Some),
        }
    };
    let monthly_limit = nullable("monthly_limit")?;
    let used = number(extra.get("used_credits"))?;
    let utilization = nullable("utilization")?;
    let currency = extra
        .get("currency")
        .and_then(Value::as_str)
        .filter(|code| code.len() == 3 && code.bytes().all(|b| b.is_ascii_alphabetic()))
        .map_or_else(|| "USD".to_string(), str::to_uppercase);
    let window = |key: &str| -> Option<f64> {
        let window = extra.get(key)?.as_object()?;
        let limit_ok = matches!(window.get("limit"), Some(Value::Null) | None) || window.get("limit").and_then(Value::as_f64).is_some();
        limit_ok.then(|| number(window.get("used_credits"))).flatten()
    };
    let limits = match body.get("limits") {
        Some(Value::Array(limits)) => limits.clone(),
        _ => Vec::new(),
    };
    if monthly_limit.is_none() {
        if let (Some(daily), Some(weekly)) = (window("daily"), window("weekly")) {
            return Some(Spend::Unlimited { currency, daily, weekly, monthly: used });
        }
    }
    let (Some(limit), Some(utilization)) = (monthly_limit, utilization) else { return None };
    let active = limits.iter().find(|limit| limit.get("is_active").and_then(Value::as_bool) == Some(true));
    let resets_at = active
        .and_then(|limit| limit.get("resets_at"))
        .and_then(Value::as_str)
        .filter(|at| chrono::DateTime::parse_from_rfc3339(at).is_ok() || chrono::NaiveDate::parse_from_str(at, "%Y-%m-%d").is_ok())
        .map(str::to_string);
    let group = active.and_then(|limit| limit.get("group")).and_then(Value::as_str);
    let period = PERIODS.iter().copied().find(|period| Some(*period) == group);
    Some(Spend::Limited { used, limit, currency, utilization, resets_at, period })
}

fn style(amounts: &[f64]) -> MoneyStyle {
    if amounts.iter().all(|amount| amount % 100.0 == 0.0) {
        MoneyStyle::Fit
    } else {
        MoneyStyle::Precise
    }
}

pub(crate) fn unlimited_text(currency: &str, daily: f64, weekly: f64, monthly: f64) -> String {
    let amounts = [daily, weekly, monthly];
    let style = style(&amounts);
    PERIODS.iter().zip(amounts).map(|(period, amount)| format!("{} {}", money_as(amount, currency, style), period_words(period))).collect::<Vec<_>>().join(" \u{b7} ")
}

pub(crate) fn limit_text(used: f64, limit: f64, currency: &str, period: Option<&str>) -> String {
    let style = style(&[used, limit]);
    format!("{} / {} spent{}", money_as(used, currency, style), money_as(limit, currency, style), period.map_or(String::new(), |period| format!(" {}", period_words(period))))
}

pub(crate) fn usage_paragraph(spend: &Spend, reset: Option<&str>) -> String {
    match spend {
        Spend::Unlimited { currency, daily, weekly, monthly } => format!("\n\nSpend (UTC): {}", unlimited_text(currency, *daily, *weekly, *monthly)),
        Spend::Limited { used, limit, currency, period, utilization, .. } => {
            let mut text = format!("\n\nSpend limit: {} ({}%)", limit_text(*used, *limit, currency, *period), utilization.round() as i64);
            if let Some(reset) = reset {
                text.push_str(&format!(" \u{b7} resets {reset}"));
            }
            text
        }
    }
}

pub(crate) fn status_line_fields(spend: &Spend) -> Map<String, Value> {
    let mut fields = Map::new();
    if let Spend::Limited { used, limit, currency, period, .. } = spend {
        if currency == "USD" {
            fields.insert("used_usd".into(), json!(used / 100.0));
            fields.insert("limit_usd".into(), json!(limit / 100.0));
            if let Some(period) = period {
                fields.insert("period".into(), json!(period));
            }
        }
    }
    fields
}

#[derive(Default)]
struct Cache {
    last: Option<Spend>,
    sign_in: Option<String>,
    last_read_at: i64,
    reading: Option<Shared<BoxFuture<'static, Option<Spend>>>>,
}

super::state!(CACHE: Option<Cache> = None);

fn with_cache<R>(edit: impl FnOnce(&mut Cache) -> R) -> R {
    CACHE.with(|cache| edit(cache.get_or_insert_with(Cache::default)))
}

fn sign_in_key(auth: &super::GatewayAuth) -> String {
    let id = super::subject(auth).unwrap_or_else(|| sha2::Sha256::digest(auth.jwt.as_bytes()).iter().take(8).map(|byte| format!("{byte:02x}")).collect());
    format!("{}\0{id}", auth.url)
}

pub(crate) fn last() -> Option<Spend> {
    let key = super::held().map(|auth| sign_in_key(&auth));
    with_cache(|cache| cache.last.clone().filter(|_| cache.sign_in.is_some() && cache.sign_in == key))
}

pub(crate) fn refresh_if_stale(limits_updated_at: i64) {
    let last_read_at = with_cache(|cache| cache.last_read_at);
    if limits_updated_at > last_read_at && super::now_ms() - last_read_at > STALE_MS {
        tokio::spawn(read());
    }
}

pub(crate) async fn read() -> Option<Spend> {
    let running = with_cache(|cache| cache.reading.clone());
    if let Some(running) = running {
        return running.await;
    }
    let reading: Shared<BoxFuture<'static, Option<Spend>>> = async {
        let spend = read_once().await;
        with_cache(|cache| cache.reading = None);
        spend
    }
    .boxed()
    .shared();
    with_cache(|cache| cache.reading = Some(reading.clone()));
    reading.await
}

async fn read_once() -> Option<Spend> {
    with_cache(|cache| cache.last_read_at = super::now_ms());
    if super::held().is_none() {
        with_cache(|cache| cache.last = None);
        return None;
    }
    super::refresh::ensure_fresh(false).await;
    let Some(auth) = super::held() else {
        with_cache(|cache| cache.last = None);
        return None;
    };
    let url = format!("{}/api/oauth/usage", auth.url);
    let pin = if auth.pinned() { super::storage::pinned_fingerprint(&super::address::hostname(&url)).ok().flatten() } else { None };
    let client = super::tls::client(pin.as_deref(), &url, TIMEOUT_MS).ok()?;
    let sent = client.get(&url).header("authorization", format!("Bearer {}", auth.jwt)).header("user-agent", super::user_agent()).timeout(Duration::from_millis(TIMEOUT_MS)).send().await;
    let outcome = match sent {
        Ok(response) if response.status().as_u16() == 200 => match response.json::<Value>().await {
            Ok(body) => Ok(parse(&body)),
            Err(error) => Err((super::tls::error_text(&error), false)),
        },
        Ok(response) if response.status().as_u16() == 404 => Ok(None),
        Ok(response) => Err((format!("Request failed with status code {}", response.status().as_u16()), false)),
        Err(error) => Err((super::tls::error_text(&error), error.is_timeout() || error.is_connect())),
    };
    match outcome {
        Ok(spend) => {
            let key = sign_in_key(&auth);
            with_cache(|cache| {
                cache.last = spend.clone();
                cache.sign_in = Some(key);
            });
            spend
        }
        Err((text, transient)) => {
            super::log("DEBUG", &format!("[gateway-usage] read failed: {text}"));
            if !transient {
                with_cache(|cache| cache.last = None);
            }
            None
        }
    }
}
