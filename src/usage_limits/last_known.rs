use serde_json::{json, Map, Value};

use super::{account_uuid, call, debug, now_ms, profile_scope, subscriber, warn, CallError, UsageRead};

const PERSISTED_MS: f64 = 3_600_000.0;
const SNAPSHOT_MS: f64 = 60_000.0;
const HOLD_MS: f64 = 300_000.0;
const HOLD_MAX_MS: f64 = 3_600_000.0;
const BODY_UNITS: usize = 200;
const CACHE_KEY: &str = "cachedUsageUtilization";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Via {
    Envelope,
    Http429,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Source {
    Headers,
    Persisted,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Seed {
    pub utilization: Value,
    pub source: Source,
    pub fetched_at_ms: Option<f64>,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Read {
    Ok(Value),
    NoProfileScope(Value),
    Empty,
    Unavailable { via: Option<Via>, held_until_ms: Option<f64>, body: Option<String> },
    Seeded { utilization: Value, via: Option<Via>, source: Source, fetched_at_ms: Option<f64>, held_until_ms: Option<f64> },
}

pub(crate) fn cut_body(text: &str) -> String {
    if text.encode_utf16().count() <= BODY_UNITS {
        return text.to_string();
    }
    let mut out = crate::scheduled_firing::truncate_units(text, BODY_UNITS);
    out.push('\u{2026}');
    out
}

fn percent(fraction: f64) -> f64 {
    ((fraction * 1000.0 + 0.5).floor() / 10.0).min(100.0)
}

fn iso(seconds: f64) -> Option<String> {
    use chrono::TimeZone;
    chrono::Utc
        .timestamp_millis_opt((seconds * 1000.0) as i64)
        .single()
        .map(|at| at.to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
}

pub(crate) fn has_model_scoped(limits: Option<&Value>) -> bool {
    limits.and_then(Value::as_array).is_some_and(|limits| {
        limits.iter().any(|limit| {
            limit.get("kind").and_then(Value::as_str) == Some("weekly_scoped")
                && limit.pointer("/scope/model/display_name").is_some_and(Value::is_string)
        })
    })
}

fn scoped_limit(window: Option<(f64, f64)>) -> Option<Value> {
    let (utilization, resets_at) = window?;
    let models = crate::tui::usage_tab::overage_included_models();
    let first = models.first()?.clone();
    let persisted = persisted();
    let weeks = crate::tui::usage_tab::model_weeks(persisted.as_ref().and_then(|(usage, _)| usage.get("limits")), &models);
    let name = match weeks.as_slice() {
        [(_, display, _)] => display.clone(),
        _ => first,
    };
    Some(json!({
        "kind": "weekly_scoped",
        "group": "weekly",
        "percent": percent(utilization),
        "resets_at": iso(resets_at),
        "scope": {"model": {"display_name": name}},
    }))
}

fn window(windows: &[(&'static str, f64, f64)], name: &str) -> Option<(f64, f64)> {
    windows.iter().find(|(window, ..)| *window == name).map(|(_, utilization, resets_at)| (*utilization, *resets_at))
}

pub(crate) fn seed() -> Option<Seed> {
    let raw = crate::quota_state::raw_windows();
    let five = window(&raw, "five_hour");
    let seven = window(&raw, "seven_day");
    if five.is_none() && seven.is_none() {
        return persisted().map(|(utilization, fetched_at_ms)| Seed { utilization, source: Source::Persisted, fetched_at_ms: Some(fetched_at_ms) });
    }
    let mut utilization = Map::new();
    for (key, reading) in [("five_hour", five), ("seven_day", seven)] {
        if let Some((fraction, resets_at)) = reading {
            utilization.insert(key.into(), json!({"utilization": percent(fraction), "resets_at": iso(resets_at)}));
        }
    }
    if let Some(limit) = scoped_limit(window(&crate::quota_state::current_windows(), "seven_day_overage_included")) {
        utilization.insert("limits".into(), json!([limit]));
    }
    Some(Seed { utilization: Value::Object(utilization), source: Source::Headers, fetched_at_ms: None })
}

fn window_shape(value: &Value) -> bool {
    value.as_object().is_some_and(|map| {
        map.get("utilization").is_some_and(|v| v.is_null() || v.is_number())
            && map.get("resets_at").is_some_and(|v| v.is_null() || v.is_string())
    })
}

fn nullish(map: &Map<String, Value>, key: &str, shape: impl Fn(&Value) -> bool) -> bool {
    map.get(key).is_none_or(|value| value.is_null() || shape(value))
}

fn optional_string(map: &Map<String, Value>, key: &str) -> bool {
    nullish(map, key, Value::is_string)
}

fn optional_number(map: &Map<String, Value>, key: &str) -> bool {
    nullish(map, key, Value::is_number)
}

fn nullable_number(map: &Map<String, Value>, key: &str) -> bool {
    map.get(key).is_some_and(|value| value.is_null() || value.is_number())
}

fn usage_shape(usage: &Value) -> bool {
    let Some(map) = usage.as_object() else { return false };
    let windows = ["five_hour", "seven_day", "seven_day_oauth_apps", "seven_day_opus", "seven_day_sonnet", "cinder_cove"]
        .iter()
        .all(|key| nullish(map, key, window_shape));
    let ember = nullish(map, "wattle_ember", |ember| {
        let Some(fields) = ember.as_object() else { return false };
        window_shape(ember)
            && optional_string(fields, "label")
            && ["limit_dollars", "used_dollars", "remaining_dollars"].iter().all(|key| optional_number(fields, key))
            && nullish(fields, "periods", |periods| {
                periods.as_array().is_some_and(|periods| {
                    periods.iter().all(|period| {
                        period.get("starts_at").is_some_and(Value::is_string) && period.get("ends_at").is_some_and(Value::is_string)
                    })
                })
            })
    });
    let extra = nullish(map, "extra_usage", |extra| {
        let Some(fields) = extra.as_object() else { return false };
        fields.get("is_enabled").is_some_and(Value::is_boolean)
            && ["monthly_limit", "used_credits", "utilization"].iter().all(|key| nullable_number(fields, key))
            && optional_string(fields, "currency")
            && optional_string(fields, "disabled_reason")
    });
    let limits = nullish(map, "limits", |limits| {
        limits.as_array().is_some_and(|limits| {
            limits.iter().all(|limit| {
                let Some(fields) = limit.as_object() else { return false };
                let named = |value: &Value| value.as_object().is_some_and(|scope| scope.get("display_name").is_some_and(Value::is_string));
                ["kind", "group", "severity"].iter().all(|key| fields.get(*key).is_some_and(Value::is_string))
                    && fields.get("percent").is_some_and(Value::is_number)
                    && fields.get("resets_at").is_some_and(|v| v.is_null() || v.is_string())
                    && fields.get("is_active").is_some_and(Value::is_boolean)
                    && nullish(fields, "scope", |scope| {
                        scope.as_object().is_some_and(|scope| nullish(scope, "model", named) && nullish(scope, "surface", named))
                    })
            })
        })
    });
    windows && ember && extra && limits
}

pub(crate) fn persisted() -> Option<(Value, f64)> {
    let root = crate::config::read_global_root();
    let cache = root.get(CACHE_KEY)?;
    let fetched_at_ms = cache.get("fetchedAtMs").and_then(Value::as_f64)?;
    let account = cache.get("accountUuid");
    if account.is_some_and(|account| !account.is_string()) {
        return None;
    }
    let usage = cache.get("utilization").filter(|usage| usage_shape(usage))?;
    if account.and_then(Value::as_str) != account_uuid().as_deref() {
        let _ = crate::config::transact_global(|root| {
            if let Some(map) = root.as_object_mut() {
                map.remove(CACHE_KEY);
            }
            Ok(())
        });
        return None;
    }
    let age = now_ms() - fetched_at_ms;
    if !(0.0..=PERSISTED_MS).contains(&age) {
        return None;
    }
    Some((usage.clone(), fetched_at_ms))
}

fn snapshot() -> Option<(Value, f64)> {
    let (usage, fetched_at_ms) = persisted()?;
    let age = now_ms() - fetched_at_ms;
    if age >= SNAPSHOT_MS || crate::quota_state::last_applied_ms() > fetched_at_ms {
        return None;
    }
    Some((usage, age))
}

fn persist(usage: &Value, asked_for: Option<&str>) {
    let account = account_uuid();
    if account.as_deref() != asked_for {
        return;
    }
    let now = now_ms();
    let _ = crate::config::transact_global(|root| {
        let Some(map) = root.as_object_mut() else { return Ok(()) };
        let age = map
            .get(CACHE_KEY)
            .filter(|cache| cache.get("accountUuid").and_then(Value::as_str) == account.as_deref())
            .and_then(|cache| cache.get("fetchedAtMs").and_then(Value::as_f64))
            .map_or(f64::INFINITY, |fetched| now - fetched);
        if (0.0..SNAPSHOT_MS).contains(&age) {
            return Ok(());
        }
        let mut cache = Map::new();
        cache.insert("fetchedAtMs".into(), json!(now));
        if let Some(account) = &account {
            cache.insert("accountUuid".into(), json!(account));
        }
        cache.insert("utilization".into(), usage.clone());
        map.insert(CACHE_KEY.into(), Value::Object(cache));
        Ok(())
    });
}

fn seeded(seed: Seed, via: Option<Via>, held_until_ms: Option<f64>) -> Read {
    Read::Seeded { utilization: seed.utilization, via, source: seed.source, fetched_at_ms: seed.fetched_at_ms, held_until_ms }
}

pub(crate) fn settle(answer: Result<super::Answer, CallError>, profile: bool, now: f64, seed: impl FnOnce() -> Option<Seed>) -> Read {
    let answer = match answer {
        Ok(answer) if answer.ok() => answer,
        Ok(answer) => {
            debug(&format!("Failed to load usage data: Request failed with status code {}", answer.status));
            let via = (answer.status == 429).then_some(Via::Http429);
            let held_until_ms = (via.is_some() && crate::config::growthbook_feature("tengu_federated_robin") != Some(Value::Bool(false)))
                .then(|| now + answer.retry_after_ms.filter(|ms| *ms > 0.0).unwrap_or(HOLD_MS).min(HOLD_MAX_MS));
            if let Some(seed) = seed() {
                return seeded(seed, via, held_until_ms);
            }
            return Read::Unavailable { via, held_until_ms, body: answer.body.as_ref().map(|body| cut_body(&body.to_string())) };
        }
        Err(_) => {
            debug("Failed to load usage data");
            if let Some(seed) = seed() {
                return seeded(seed, None, None);
            }
            return Read::Unavailable { via: None, held_until_ms: None, body: None };
        }
    };
    let Some(body) = answer.body else { return Read::Empty };
    let answered = super::usage_answered(&body);
    if !body.is_object() || (profile && !answered) {
        warn("Usage fetch returned a fieldless or non-object body (in-band error)");
        let via = (body.pointer("/error/type").and_then(Value::as_str) == Some("rate_limit_error")).then_some(Via::Envelope);
        if let Some(seed) = seed() {
            return seeded(seed, via, None);
        }
        return Read::Unavailable { via, held_until_ms: None, body: Some(cut_body(&body.to_string())) };
    }
    if !answered {
        let usage = seed().filter(|seed| seed.source == Source::Headers).map_or(body, |seed| seed.utilization);
        return Read::NoProfileScope(usage);
    }
    Read::Ok(body)
}

fn with_header_week(read: Read) -> Read {
    let headers = matches!(read, Read::NoProfileScope(_) | Read::Seeded { source: Source::Headers, .. });
    if !headers {
        return read;
    }
    let Some(week) = window(&crate::quota_state::current_windows(), "seven_day_overage_included") else { return read };
    let limit = scoped_limit(Some(week));
    let replace = |usage: &mut Value| {
        if let Some(map) = usage.as_object_mut() {
            map.remove("limits");
            if let Some(limit) = limit.clone() {
                map.insert("limits".into(), json!([limit]));
            }
        }
    };
    match read {
        Read::NoProfileScope(mut usage) => {
            replace(&mut usage);
            Read::NoProfileScope(usage)
        }
        Read::Seeded { mut utilization, via, source, fetched_at_ms, held_until_ms } => {
            replace(&mut utilization);
            Read::Seeded { utilization, via, source, fetched_at_ms, held_until_ms }
        }
        other => other,
    }
}

pub(crate) async fn read() -> Read {
    let asked_for = account_uuid();
    let profile = subscriber() && profile_scope();
    if profile {
        if let Some((usage, age)) = snapshot() {
            debug(&format!("Usage read answered from a snapshot {}s old; endpoint not asked", (age / 1000.0).round()));
            return Read::Ok(usage);
        }
    }
    let answer = call(reqwest::Method::GET, &UsageRead::Plain.path(), None, &[], std::time::Duration::from_secs(5)).await;
    let read = settle(answer, profile, now_ms(), seed);
    if let Read::Ok(usage) = &read {
        persist(usage, asked_for.as_deref());
    }
    with_header_week(read)
}

pub(crate) fn utilization(read: &Read) -> Option<&Value> {
    match read {
        Read::Ok(usage) | Read::Seeded { utilization: usage, .. } => Some(usage),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::usage_limits::Answer;

    fn headers_seed() -> Option<Seed> {
        Some(Seed { utilization: json!({"five_hour": {"utilization": 40.0, "resets_at": null}}), source: Source::Headers, fetched_at_ms: None })
    }

    #[test]
    fn a_refused_read_falls_back_to_the_seed_with_its_hold() {
        let answer = Ok(Answer { status: 429, body: None, retry_after_ms: Some(90_000.0) });
        let Read::Seeded { via, held_until_ms, source, .. } = settle(answer, true, 1_000.0, headers_seed) else { panic!("seeded") };
        assert_eq!(via, Some(Via::Http429));
        assert_eq!(held_until_ms, Some(91_000.0));
        assert_eq!(source, Source::Headers);
        let answer = Ok(Answer { status: 429, body: None, retry_after_ms: None });
        assert_eq!(
            settle(answer, true, 0.0, || None),
            Read::Unavailable { via: Some(Via::Http429), held_until_ms: Some(HOLD_MS), body: None }
        );
    }

    #[test]
    fn an_in_band_rate_limit_is_an_envelope_refusal() {
        let body = json!({"error": {"type": "rate_limit_error"}});
        let answer = Ok(Answer { status: 200, body: Some(body), retry_after_ms: None });
        let Read::Seeded { via, held_until_ms, .. } = settle(answer, true, 0.0, headers_seed) else { panic!("seeded") };
        assert_eq!((via, held_until_ms), (Some(Via::Envelope), None));
    }

    #[test]
    fn a_sign_in_without_profile_shows_the_header_usage() {
        let answer = Ok(Answer { status: 200, body: Some(json!({"other": 1})), retry_after_ms: None });
        assert_eq!(settle(answer, false, 0.0, headers_seed), Read::NoProfileScope(headers_seed().unwrap().utilization));
    }

    #[test]
    fn the_persisted_schema_rejects_a_window_without_its_reset() {
        assert!(usage_shape(&json!({"five_hour": {"utilization": 3, "resets_at": null}, "limits": null})));
        assert!(!usage_shape(&json!({"five_hour": {"utilization": 3}})));
        assert!(!usage_shape(&json!({"extra_usage": {"is_enabled": true}})));
    }

    #[test]
    fn header_fractions_read_as_tenths_of_a_percent() {
        assert_eq!(percent(0.4237), 42.4);
        assert_eq!(percent(1.2), 100.0);
        assert_eq!(cut_body(&"x".repeat(201)).chars().count(), 201);
    }
}
