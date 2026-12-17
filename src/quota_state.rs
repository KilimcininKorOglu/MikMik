use std::sync::Mutex;

use reqwest::header::HeaderMap;
use serde_json::{json, Map, Value};

const WINDOWS: [(&str, &str); 4] =
    [("five_hour", "5h"), ("seven_day", "7d"), ("seven_day_overage_included", "7d_oi"), ("overage", "overage")];

const EARLY_WARNINGS: [(&str, f64, &[(f64, f64)]); 2] = [
    ("five_hour", 18000.0, &[(0.9, 0.72)]),
    ("seven_day", 604800.0, &[(0.75, 0.6), (0.5, 0.35), (0.25, 0.15)]),
];

const SEEN_WINDOW_MS: f64 = 1_800_000.0;
const REJECTION_REANNOUNCE_MS: f64 = 30_000.0;
const ORG_REFUSALS: [&str; 2] = ["org_level_disabled_until", "org_spend_cap_reached"];
pub const SPEND_LIMIT: &str = "individual spend limit";
pub const USAGE_LIMIT: &str = "individual usage limit";
const ADMIN_URL: &str = "https://claude.ai/admin-settings/usage";
const PERSONAL_URL: &str = "https://claude.ai/settings/usage?from=cc_cli_limit_message";

#[derive(Clone, Debug, Default)]
pub struct Limits {
    pub status: String,
    pub resets_at: Option<f64>,
    pub fallback_available: bool,
    pub rate_limit_type: Option<String>,
    pub utilization: Option<f64>,
    pub overage_status: Option<String>,
    pub overage_resets_at: Option<f64>,
    pub overage_disabled_reason: Option<String>,
    pub overage_scope: Option<String>,
    pub upgrade_paths: Option<Vec<String>>,
    pub is_using_overage: bool,
    pub overage_in_use: bool,
    pub surpassed_threshold: Option<f64>,
    pub overage_period_monthly: Option<f64>,
    pub overage_period_channel: Option<f64>,
    pub error_code: Option<String>,
    pub can_user_purchase_credits: Option<bool>,
    pub has_chargeable_saved_payment_method: Option<bool>,
    pub grace_active: bool,
    pub grace_paid_by: Option<&'static str>,
}

impl Limits {
    fn allowed() -> Self {
        Limits { status: "allowed".into(), ..Default::default() }
    }

    fn same(&self, other: &Limits) -> bool {
        format!("{self:?}") == format!("{other:?}")
    }

    pub fn blocks_until_reset(&self) -> bool {
        self.status == "rejected"
            && self.resets_at.is_some_and(f64::is_finite)
            && !self.is_using_overage
            && !self.overage_in_use
    }

    fn expired(&self, now_ms: f64) -> bool {
        self.status == "rejected" && self.resets_at.is_some_and(|at| at * 1000.0 <= now_ms)
    }
}

#[derive(Clone, Copy, Debug, Default)]
struct Reading {
    utilization: Option<f64>,
    resets_at: Option<f64>,
    surpassed: Option<f64>,
}

impl Reading {
    fn tracked(&self) -> bool {
        self.surpassed.is_some() || self.utilization.is_some() && self.resets_at.is_some()
    }

    fn pair(&self) -> Option<(f64, f64)> {
        Some((self.utilization?, self.resets_at?))
    }
}

#[derive(Clone, Debug)]
struct Seen {
    utilization: f64,
    resets_at: f64,
    observed_ms: f64,
    surpassed: Option<f64>,
    upgrade_paths: Option<Vec<String>>,
    fallback: bool,
}

impl Seen {
    fn reading(&self) -> Reading {
        Reading { utilization: Some(self.utilization), resets_at: Some(self.resets_at), surpassed: self.surpassed }
    }
}

struct Parsed {
    base: Limits,
    own: Limits,
    readings: [Option<Reading>; 4],
}

#[derive(Default)]
struct Store {
    current: Option<Limits>,
    raw: [Option<(f64, f64)>; 4],
    seen: [Option<Seen>; 4],
    emitted_parts: [Option<String>; 4],
    last_applied_ms: f64,
    epoch: u64,
    observed: bool,
    retired_ms: [Option<f64>; 4],
    generation: u64,
    reannounced: Vec<(f64, f64)>,
    wrap_up: WrapUp,
    emitted_grace_extra: Option<String>,
    levels_surpassed: [Option<f64>; 4],
    near_limit_hint: bool,
    near_limit_key: Option<f64>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct GraceZone {
    pub rate_limit_type: &'static str,
    pub resets_at: Option<f64>,
    pub extra_usage_status: Option<String>,
    pub paid_by: &'static str,
}

struct GraceReading {
    zone: Option<GraceZone>,
    covered: bool,
}

fn grace_utilization(headers: &HeaderMap, name: &str) -> f64 {
    let value = header(headers, name).map_or(0.0, js_number);
    if value.is_finite() { value.clamp(0.0, 1.0) } else { 0.0 }
}

fn grace_reset(headers: &HeaderMap, name: &str, now_ms: f64) -> Option<f64> {
    let value = js_number(header(headers, name)?);
    (value.is_finite() && value * 1000.0 > now_ms).then(|| js_round(value))
}

fn grace_reading(headers: &HeaderMap, now_ms: f64) -> Option<GraceReading> {
    let status = header(headers, "status")?;
    let five_hour = grace_utilization(headers, "grace-5h-utilization");
    let seven_day = grace_utilization(headers, "grace-7d-utilization");
    if header(headers, "grace-status") == Some("eligible") || five_hour == 0.0 && seven_day == 0.0 {
        return Some(GraceReading { zone: None, covered: false });
    }
    let five_hour_reset = grace_reset(headers, "5h-reset", now_ms);
    let seven_day_reset = grace_reset(headers, "7d-reset", now_ms);
    let five_hour_first =
        five_hour > 0.0 && five_hour_reset.is_some_and(|five| seven_day_reset.is_none_or(|seven| five > seven));
    let weekly = seven_day > 0.0 && !five_hour_first;
    let extra_usage_status =
        header(headers, "overage-status").filter(|status| matches!(*status, "allowed" | "allowed_warning")).map(str::to_string);
    let paid_by = if status == "rejected" && extra_usage_status.is_some() { "credits" } else { "allowance" };
    let covered = extra_usage_status.is_some() || header(headers, "overage-in-use") == Some("true");
    let zone = GraceZone {
        rate_limit_type: if weekly { "seven_day" } else { "five_hour" },
        resets_at: if weekly { seven_day_reset } else { five_hour_reset },
        extra_usage_status,
        paid_by,
    };
    Some(GraceReading { zone: Some(zone), covered })
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
enum TurnNote {
    #[default]
    None,
    Owed,
    Taken,
    Placed,
}

#[derive(Default)]
struct WrapUp {
    zone: Option<GraceZone>,
    covered: bool,
    turn_note: TurnNote,
    fence_ms: f64,
}

impl WrapUp {
    fn get_zone(&self, now_ms: f64) -> Option<&GraceZone> {
        self.zone.as_ref().filter(|zone| zone.resets_at.is_none_or(|at| now_ms / 1000.0 < at))
    }

    fn apply_response(&mut self, headers: &HeaderMap, now_ms: f64) {
        let Some(reading) = grace_reading(headers, now_ms) else { return };
        if now_ms < self.fence_ms {
            return;
        }
        self.fence_ms = now_ms;
        if reading.zone.as_ref().is_none_or(|zone| zone.resets_at.is_some()) {
            self.drop_ended_zone(now_ms);
        }
        let covered = reading.zone.is_some() && reading.covered;
        let holding = self.get_zone(now_ms).is_some();
        let held = reading.zone.filter(|zone| holding || zone.paid_by == "allowance");
        self.covered = held.is_some() && covered;
        if held.is_none() || covered {
            self.turn_note = TurnNote::None;
        } else if self.turn_note == TurnNote::None {
            self.turn_note = TurnNote::Owed;
        }
        self.zone = held;
    }

    fn drop_ended_zone(&mut self, now_ms: f64) {
        if self.zone.is_some() && self.get_zone(now_ms).is_none() {
            self.zone = None;
            self.covered = false;
            self.turn_note = TurnNote::None;
        }
    }

    fn on_refused(&mut self) {
        if let Some(zone) = &mut self.zone {
            zone.extra_usage_status = None;
        }
        self.covered = false;
    }

    fn leave(&mut self, now_ms: f64) {
        self.zone = None;
        self.covered = false;
        self.turn_note = TurnNote::None;
        self.fence_ms = self.fence_ms.max(now_ms);
    }

    fn take_turn_note(&mut self, now_ms: f64) -> bool {
        self.drop_ended_zone(now_ms);
        if self.turn_note != TurnNote::Owed {
            return false;
        }
        self.turn_note = TurnNote::Taken;
        true
    }

    fn mark_start_note_placed(&mut self) {
        if self.turn_note == TurnNote::Taken {
            self.turn_note = TurnNote::Placed;
        }
    }

    fn continue_after_wrap_up_at(&self, now_ms: f64) -> Option<(f64, &'static str)> {
        let zone = self.get_zone(now_ms)?;
        let at = zone.resets_at.filter(|_| self.turn_note == TurnNote::Placed && !self.covered)?;
        Some((at, zone.rate_limit_type))
    }

    fn subagent_note_due(&self, now_ms: f64) -> bool {
        self.get_zone(now_ms).is_some() && !self.covered
    }
}

static STORE: Mutex<Option<Store>> = Mutex::new(None);

fn with_store<T>(f: impl FnOnce(&mut Store) -> T) -> T {
    let mut guard = STORE.lock().unwrap_or_else(|error| error.into_inner());
    f(guard.get_or_insert_with(Store::default))
}

pub(crate) use crate::util::now_ms_frac as now_ms;

pub(crate) fn js_number(text: &str) -> f64 {
    let text = text.trim();
    match text {
        "" => 0.0,
        "Infinity" | "+Infinity" => f64::INFINITY,
        "-Infinity" => f64::NEG_INFINITY,
        _ if text.starts_with(|c: char| c.is_ascii_digit() || matches!(c, '.' | '+' | '-')) => {
            text.parse().unwrap_or(f64::NAN)
        }
        _ => f64::NAN,
    }
}

fn js_round(value: f64) -> f64 {
    if value.is_finite() { (value + 0.5).floor() } else { value }
}

pub(crate) fn js_value(value: f64) -> Value {
    if !value.is_finite() {
        Value::Null
    } else if value.fract() == 0.0 && value.abs() < 9_007_199_254_740_992.0 {
        json!(value as i64)
    } else {
        json!(value)
    }
}

fn header<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(format!("anthropic-ratelimit-unified-{name}")).and_then(|value| value.to_str().ok())
}

fn truthy(headers: &HeaderMap, name: &str) -> Option<String> {
    header(headers, name).filter(|value| !value.is_empty()).map(str::to_string)
}

fn scope(headers: &HeaderMap) -> Option<String> {
    header(headers, "overage-scope")
        .filter(|scope| matches!(*scope, "service" | "channel" | "group_pool" | "organization"))
        .map(str::to_string)
}

fn finite(headers: &HeaderMap, name: &str) -> Option<f64> {
    header(headers, name).filter(|value| !value.is_empty()).map(js_number).filter(|value| value.is_finite())
}

fn readings(headers: &HeaderMap) -> [Option<Reading>; 4] {
    WINDOWS.map(|(_, infix)| {
        let reading = Reading {
            utilization: finite(headers, &format!("{infix}-utilization")),
            resets_at: finite(headers, &format!("{infix}-reset")).map(js_round),
            surpassed: finite(headers, &format!("{infix}-surpassed-threshold")),
        };
        (reading.utilization.is_some() || reading.resets_at.is_some() || reading.surpassed.is_some()).then_some(reading)
    })
}

fn elapsed_share(resets_at: f64, seconds: f64, now_ms: f64) -> f64 {
    ((now_ms / 1000.0 - (resets_at - seconds)) / seconds).clamp(0.0, 1.0)
}

fn early_warning(tracked: &[Option<Reading>; 4], fallback: bool, now_ms: f64) -> Option<Limits> {
    for (index, (window, _)) in WINDOWS.iter().enumerate() {
        if let Some(reading) = tracked[index].filter(|reading| reading.surpassed.is_some()) {
            return Some(Limits {
                status: "allowed_warning".into(),
                resets_at: reading.resets_at,
                rate_limit_type: Some((*window).into()),
                utilization: reading.utilization,
                fallback_available: fallback,
                surpassed_threshold: reading.surpassed,
                ..Default::default()
            });
        }
    }
    EARLY_WARNINGS.iter().find_map(|(window, seconds, thresholds)| {
        let index = WINDOWS.iter().position(|(name, _)| name == window)?;
        let (utilization, resets_at) = tracked[index]?.pair()?;
        let elapsed = elapsed_share(resets_at, *seconds, now_ms);
        thresholds.iter().any(|(level, share)| utilization >= *level && elapsed <= *share).then(|| Limits {
            status: "allowed_warning".into(),
            resets_at: Some(resets_at),
            rate_limit_type: Some((*window).into()),
            utilization: Some(utilization),
            fallback_available: fallback,
            ..Default::default()
        })
    })
}

fn with_base(warning: Limits, upgrade_paths: Option<Vec<String>>, base: &Limits) -> Limits {
    let carried = !base.grace_active;
    Limits {
        upgrade_paths: upgrade_paths.or(warning.upgrade_paths),
        overage_status: base.overage_status.clone().filter(|_| carried),
        overage_resets_at: base.overage_resets_at.filter(|_| carried),
        overage_disabled_reason: base.overage_disabled_reason.clone().filter(|_| carried),
        overage_in_use: base.overage_in_use,
        overage_period_monthly: base.overage_period_monthly,
        overage_period_channel: base.overage_period_channel,
        grace_active: base.grace_active,
        ..warning
    }
}

fn parse(headers: &HeaderMap, now_ms: f64, zone: Option<&GraceZone>) -> Parsed {
    let status = truthy(headers, "status").unwrap_or_else(|| "allowed".into());
    let overage_status = truthy(headers, "overage-status");
    let rounded = |name: &str| truthy(headers, name).map(|value| js_round(js_number(&value)));
    let is_using_overage = status == "rejected" && matches!(overage_status.as_deref(), Some("allowed" | "allowed_warning"));
    let base = Limits {
        is_using_overage,
        status: if status == "allowed_warning" { "allowed".into() } else { status },
        resets_at: rounded("reset"),
        fallback_available: header(headers, "fallback") == Some("available"),
        rate_limit_type: truthy(headers, "representative-claim"),
        utilization: None,
        overage_status,
        overage_resets_at: rounded("overage-reset").filter(|value| *value != 0.0 && !value.is_nan()),
        overage_disabled_reason: truthy(headers, "overage-disabled-reason"),
        overage_scope: scope(headers),
        upgrade_paths: truthy(headers, "upgrade-paths").map(|paths| paths.split(',').map(|path| path.trim().to_string()).collect()),
        overage_in_use: header(headers, "overage-in-use") == Some("true"),
        surpassed_threshold: None,
        overage_period_monthly: truthy(headers, "overage-period-monthly-utilization").map(|v| js_number(&v)).filter(|v| v.is_finite()),
        overage_period_channel: truthy(headers, "overage-period-channel-utilization").map(|v| js_number(&v)).filter(|v| v.is_finite()),
        error_code: None,
        can_user_purchase_credits: None,
        has_chargeable_saved_payment_method: None,
        grace_active: zone.is_some(),
        grace_paid_by: zone.filter(|_| is_using_overage).map(|zone| zone.paid_by),
    };
    let readings = readings(headers);
    let own = if base.status != "allowed" {
        base.clone()
    } else {
        match early_warning(&readings, base.fallback_available, now_ms) {
            Some(warning) => with_base(warning, base.upgrade_paths.clone(), &base),
            None => base.clone(),
        }
    };
    Parsed { base, own, readings }
}

fn credit_details(body: &Value) -> Limits {
    let details = body.pointer("/error/details");
    if details.and_then(|details| details.get("error_code")).and_then(Value::as_str) != Some("credits_required") {
        return Limits::default();
    }
    let details = details.unwrap_or(&Value::Null);
    Limits {
        error_code: Some("credits_required".into()),
        overage_disabled_reason: details.get("disabled_reason").and_then(Value::as_str).map(str::to_string),
        can_user_purchase_credits: details.get("can_user_purchase_credits").and_then(Value::as_bool),
        has_chargeable_saved_payment_method: details.get("has_chargeable_saved_payment_method").and_then(Value::as_bool),
        ..Limits::default()
    }
}

fn as_rejected(limits: Limits, body: &Value) -> Limits {
    let details = credit_details(body);
    Limits {
        status: "rejected".into(),
        overage_disabled_reason: details.overage_disabled_reason.or(limits.overage_disabled_reason),
        error_code: details.error_code.or(limits.error_code),
        can_user_purchase_credits: details.can_user_purchase_credits.or(limits.can_user_purchase_credits),
        has_chargeable_saved_payment_method: details
            .has_chargeable_saved_payment_method
            .or(limits.has_chargeable_saved_payment_method),
        ..limits
    }
}

pub fn refused_limits(headers: &HeaderMap, body: &Value) -> Limits {
    as_rejected(parse(headers, now_ms(), None).own, body)
}

pub fn named_refusal(headers: &HeaderMap) -> Option<Limits> {
    if truthy(headers, "representative-claim").is_none() && truthy(headers, "overage-status").is_none() {
        return None;
    }
    Some(refusal_fields(headers))
}

pub fn refusal_fields(headers: &HeaderMap) -> Limits {
    let rounded = |name: &str| truthy(headers, name).map(|value| js_round(js_number(&value)));
    Limits {
        status: "rejected".into(),
        resets_at: rounded("reset"),
        rate_limit_type: truthy(headers, "representative-claim"),
        overage_status: truthy(headers, "overage-status"),
        overage_resets_at: rounded("overage-reset"),
        overage_disabled_reason: truthy(headers, "overage-disabled-reason"),
        overage_scope: scope(headers),
        ..Default::default()
    }
}

pub fn refusal_info(limits: &Limits, extra: Option<&crate::rate_limits::Extra>) -> Value {
    let mut info = Map::new();
    info.insert("status".into(), json!(limits.status));
    if let Some(at) = limits.resets_at {
        info.insert("resetsAt".into(), js_value(at));
    }
    if let Some(kind) = &limits.rate_limit_type {
        info.insert("rateLimitType".into(), json!(kind));
    }
    if let Some(utilization) = limits.utilization {
        info.insert("utilization".into(), js_value(utilization));
    }
    if let Some(status) = &limits.overage_status {
        info.insert("overageStatus".into(), json!(status));
    }
    if let Some(at) = limits.overage_resets_at {
        info.insert("overageResetsAt".into(), js_value(at));
    }
    if let Some(reason) = &limits.overage_disabled_reason {
        let reason = if reason == "org_spend_cap_reached" { "org_level_disabled_until" } else { reason };
        info.insert("overageDisabledReason".into(), json!(reason));
    }
    if let Some(scope) = limits.overage_scope.as_deref().filter(|scope| *scope != "organization") {
        info.insert("limitScope".into(), json!(scope));
    }
    if let Some(period) = extra.and_then(|extra| extra.member_spend_period.as_ref()) {
        info.insert("memberSpendLimit".into(), period.as_ref().map_or_else(|| json!({}), |period| json!({ "period": period })));
    }
    info.insert("isUsingOverage".into(), json!(limits.is_using_overage));
    if limits.overage_in_use {
        info.insert("overageInUse".into(), json!(true));
    }
    if let Some(threshold) = limits.surpassed_threshold {
        info.insert("surpassedThreshold".into(), js_value(threshold));
    }
    if extra.is_some_and(|extra| extra.daily_cap_paused) {
        info.insert("dailyCapPaused".into(), json!(true));
    }
    if let Some(utilization) = limits.overage_period_monthly {
        info.insert("overagePeriodMonthly".into(), json!({ "utilization": js_value(utilization) }));
    }
    if let Some(utilization) = limits.overage_period_channel {
        info.insert("overagePeriodChannel".into(), json!({ "utilization": js_value(utilization) }));
    }
    if let Some(code) = &limits.error_code {
        info.insert("errorCode".into(), json!(code));
    }
    if let Some(can) = limits.can_user_purchase_credits {
        info.insert("canUserPurchaseCredits".into(), json!(can));
    }
    if let Some(has) = limits.has_chargeable_saved_payment_method {
        info.insert("hasChargeableSavedPaymentMethod".into(), json!(has));
    }
    Value::Object(info)
}

pub fn usage_limit_params(named: &Limits, extra: &crate::rate_limits::Extra, line: &str, shown: &str) -> Option<Value> {
    if !extra.daily_cap_paused && !names_limit(line) {
        return None;
    }
    let mut params = json!({ "rate_limit_info": refusal_info(named, Some(extra)) });
    if window_reset(named).is_some_and(|(limit, reset)| shown == hit(limit, &format!(" \u{b7} resets {reset}"), false)) {
        params["plan_limit_line"] = json!(shown);
    }
    Some(params)
}

pub fn credits_refusal_params(named: Option<(&Limits, &crate::rate_limits::Extra)>, body: &Value) -> Value {
    let details = credit_details(body);
    let limits = match named {
        Some((named, _)) => Limits {
            overage_disabled_reason: named.overage_disabled_reason.clone().or(details.overage_disabled_reason),
            error_code: details.error_code,
            can_user_purchase_credits: details.can_user_purchase_credits,
            has_chargeable_saved_payment_method: details.has_chargeable_saved_payment_method,
            ..named.clone()
        },
        None => Limits { status: "rejected".into(), ..details },
    };
    json!({ "rate_limit_info": refusal_info(&limits, named.map(|(_, extra)| extra)) })
}

fn parts((utilization, resets_at): (f64, f64)) -> String {
    format!("{}@{}", js_round(utilization * 100.0), resets_at)
}

fn running((utilization, resets_at): (f64, f64), now_ms: f64) -> bool {
    let now = now_ms / 1000.0;
    utilization.is_finite() && resets_at.is_finite() && resets_at > now && resets_at < now + 31_536_000.0
}

fn tracks_seen_windows() -> bool {
    crate::config::growthbook_feature("tengu_sharded_moonbeam") != Some(Value::Bool(false))
}

impl Store {
    fn current(&self) -> Limits {
        self.current.clone().unwrap_or_else(Limits::allowed)
    }

    fn holds(&self, limits: &Limits) -> bool {
        self.current.as_ref().is_some_and(|current| current.same(limits))
    }

    fn stale(&mut self, at_ms: f64) -> bool {
        if at_ms < self.last_applied_ms {
            return true;
        }
        self.last_applied_ms = at_ms;
        self.observed = true;
        false
    }

    fn retired(&self, index: usize, at_ms: f64) -> bool {
        self.retired_ms[index].is_some_and(|retired| at_ms <= retired)
    }

    fn retire(&mut self, only: Option<&str>, at_ms: f64) {
        for (index, (window, _)) in WINDOWS.iter().enumerate() {
            if only.is_some_and(|only| only != *window) {
                continue;
            }
            if self.retired_ms[index].is_none_or(|retired| at_ms > retired) {
                self.retired_ms[index] = Some(at_ms);
            }
            if self.seen[index].as_ref().is_some_and(|seen| seen.observed_ms <= at_ms) {
                self.seen[index] = None;
            }
        }
    }

    fn apply_readings(&mut self, readings: &[Option<Reading>; 4], base: &Limits, at_ms: f64, stale: bool) {
        if base.overage_disabled_reason.as_deref().is_some_and(|reason| reason != "fetch_error" && reason != "unknown") {
            self.retire(Some("overage"), at_ms);
        }
        if !stale {
            self.raw = readings.map(|reading| reading.and_then(|reading| reading.pair()));
            self.levels_surpassed = readings.map(|reading| reading.and_then(|reading| reading.surpassed));
        }
        for index in 0..WINDOWS.len() {
            if self.retired(index, at_ms) {
                continue;
            }
            let Some(reading) = readings[index] else { continue };
            let Some((utilization, resets_at)) = reading.pair() else { continue };
            if !(utilization.is_finite() && resets_at.is_finite()) {
                continue;
            }
            if self.seen[index].as_ref().is_some_and(|seen| at_ms < seen.observed_ms) {
                continue;
            }
            self.seen[index] = Some(Seen {
                utilization,
                resets_at,
                observed_ms: at_ms,
                surpassed: reading.surpassed,
                upgrade_paths: base.upgrade_paths.clone(),
                fallback: base.fallback_available,
            });
        }
    }

    fn current_windows(&self, now_ms: f64) -> [Option<Seen>; 4] {
        let since = self.last_applied_ms - SEEN_WINDOW_MS;
        self.seen.clone().map(|seen| {
            seen.filter(|seen| seen.observed_ms >= since && running((seen.utilization, seen.resets_at), now_ms))
        })
    }

    fn derive(&self, base: &Limits, readings: &[Option<Reading>; 4], at_ms: f64, now_ms: f64) -> Limits {
        if base.status != "allowed" {
            return base.clone();
        }
        let tracks = tracks_seen_windows();
        let seen = if tracks { self.current_windows(now_ms) } else { Default::default() };
        let mut own: [Option<Reading>; 4] = [None; 4];
        let mut tracked: [Option<Reading>; 4] = [None; 4];
        for index in 0..WINDOWS.len() {
            if let Some(window) = &seen[index] {
                if window.utilization < 1.0 && window.surpassed.is_none_or(|threshold| threshold < 1.0) {
                    tracked[index] = Some(window.reading());
                }
            }
            if let Some(reading) = readings[index].filter(Reading::tracked) {
                if !(tracks && self.retired(index, at_ms)) {
                    own[index] = Some(reading);
                    tracked[index] = Some(reading);
                }
            }
        }
        let Some(warning) = early_warning(&tracked, base.fallback_available, now_ms) else {
            return base.clone();
        };
        let index = WINDOWS.iter().position(|(window, _)| Some(*window) == warning.rate_limit_type.as_deref());
        if let Some(window) = index.filter(|index| own[*index].is_none()).and_then(|index| seen[index].as_ref()) {
            let warning = Limits { fallback_available: window.fallback, ..warning };
            return with_base(warning, window.upgrade_paths.clone(), base);
        }
        with_base(warning, base.upgrade_paths.clone(), base)
    }

    fn emit(&mut self, limits: Limits) {
        self.current = Some(limits);
        self.observed = true;
        for index in 0..3 {
            if let Some(pair) = self.raw[index].filter(|(u, r)| u.is_finite() && r.is_finite()) {
                self.emitted_parts[index] = Some(parts(pair));
            }
        }
        self.emitted_grace_extra = self.wrap_up.get_zone(now_ms()).and_then(|zone| zone.extra_usage_status.clone());
        self.generation += 1;
    }

    fn observe_response(&mut self, headers: &HeaderMap, subscriber: bool, at_ms: f64) {
        if !subscriber {
            self.raw = Default::default();
            self.seen = Default::default();
            let current = self.current();
            if current.status != "allowed" || current.resets_at.is_some_and(|at| at != 0.0 && !at.is_nan()) || current.grace_active {
                self.emit(Limits::allowed());
            }
            return;
        }
        let now = now_ms();
        let zone = self.wrap_up.get_zone(now).cloned();
        let zone_extra = zone.as_ref().and_then(|zone| zone.extra_usage_status.clone());
        let Parsed { base, readings, .. } = parse(headers, now, zone.as_ref());
        let stale = self.stale(at_ms);
        self.apply_readings(&readings, &base, at_ms, stale);
        if stale {
            let mut held = Limits { grace_active: false, grace_paid_by: None, ..self.current() };
            if let Some(zone) = &zone {
                if held.status == "allowed_warning" {
                    held.overage_status = None;
                    held.overage_resets_at = None;
                    held.overage_disabled_reason = None;
                }
                held.grace_active = true;
                held.grace_paid_by = held.is_using_overage.then_some(zone.paid_by);
            }
            if !self.current().same(&held) || zone_extra != self.emitted_grace_extra {
                self.emit(held);
            }
            return;
        }
        self.note_near_limit(&base, now, near_limit_line);
        let derived = self.derive(&base, &readings, at_ms, now);
        let changed_parts = (0..3).any(|index| {
            self.raw[index]
                .filter(|(u, r)| u.is_finite() && r.is_finite())
                .is_some_and(|pair| Some(parts(pair)) != self.emitted_parts[index])
        });
        if !self.holds(&derived) || changed_parts || zone_extra != self.emitted_grace_extra {
            self.emit(derived);
        }
    }

    fn observe_rejection(&mut self, headers: &HeaderMap, body: &Value, at_ms: f64) -> Option<Limits> {
        let stale = self.stale(at_ms);
        let now = now_ms();
        let zone = self.wrap_up.get_zone(now).cloned();
        let parsed = parse(headers, now, zone.as_ref());
        self.apply_readings(&parsed.readings, &parsed.base, at_ms, stale);
        if header(headers, "status").is_some() {
            self.wrap_up.on_refused();
        }
        let refused = as_rejected(parsed.own, body);
        (!stale).then_some(refused)
    }

    fn reannounce(&mut self, refused: &Limits, now_ms: f64) -> bool {
        let reset = refused.resets_at.unwrap_or(0.0);
        if !self.holds(refused) {
            self.reannounced.retain(|(at, _)| *at != reset);
            self.reannounced.push((reset, now_ms));
            return false;
        }
        if refused.expired(now_ms) {
            return false;
        }
        self.reannounced.retain(|(at, _)| *at == 0.0 || *at * 1000.0 > now_ms);
        if let Some((_, last)) = self.reannounced.iter().find(|(at, _)| *at == reset) {
            if now_ms - last < REJECTION_REANNOUNCE_MS {
                return false;
            }
        }
        self.reannounced.retain(|(at, _)| *at != reset);
        self.reannounced.push((reset, now_ms));
        true
    }

    fn note_near_limit(&mut self, base: &Limits, now_ms: f64, line: impl FnOnce() -> f64) {
        if self.near_limit_key.is_some_and(|key| now_ms / 1000.0 > key) {
            self.near_limit_hint = false;
            self.near_limit_key = None;
        }
        let Some((utilization, resets_at)) = self.raw[0] else { return };
        if !(resets_at.is_finite() && utilization.is_finite() && resets_at * 1000.0 > now_ms) {
            return;
        }
        if utilization < NEAR_LIMIT || utilization < line() || crate::usage_limits::low_priority::active() {
            return;
        }
        if matches!(base.overage_status.as_deref(), Some("allowed" | "allowed_warning")) {
            self.near_limit_hint = false;
        } else if self.near_limit_key != Some(resets_at) {
            self.near_limit_hint = true;
            self.near_limit_key = Some(resets_at);
        }
    }
}

const NEAR_LIMIT: f64 = 0.95;

fn near_limit_line() -> f64 {
    match crate::oauth::load().and_then(|stored| stored.rate_limit_tier).as_deref() {
        Some("default_claude_max_5x") => 0.99,
        Some("default_claude_max_20x") => 0.9975,
        _ => NEAR_LIMIT,
    }
}

pub fn current() -> Limits {
    with_store(|store| store.current())
}

pub fn observed() -> bool {
    with_store(|store| store.observed)
}

pub fn generation() -> u64 {
    with_store(|store| store.generation)
}

pub fn set(limits: Limits) {
    with_store(|store| store.emit(limits));
}

pub fn grant_overage() {
    let mut limits = current();
    limits.is_using_overage = true;
    limits.overage_disabled_reason = None;
    if limits.status == "rejected" {
        limits.status = "allowed".into();
    }
    if limits.overage_status.as_deref() == Some("rejected") {
        limits.overage_status = Some("allowed".into());
    }
    set(limits);
}

pub fn observe_response(headers: &HeaderMap, subscriber: bool) {
    with_store(|store| store.observe_response(headers, subscriber, now_ms()));
}

pub fn observe_grace(headers: &HeaderMap, main_source: bool) {
    if main_source {
        with_store(|store| store.wrap_up.apply_response(headers, now_ms()));
    }
}

pub fn grace_zone() -> Option<GraceZone> {
    with_store(|store| store.wrap_up.get_zone(now_ms()).cloned())
}

pub fn reset_grace() {
    with_store(|store| {
        store.wrap_up.leave(now_ms());
        store.near_limit_hint = false;
        store.near_limit_key = None;
    });
}

pub fn grace_main_turn_started() {
    with_store(|store| store.wrap_up.turn_note = TurnNote::None);
}

pub fn take_grace_turn_note() -> bool {
    with_store(|store| store.wrap_up.take_turn_note(now_ms()))
}

pub fn grace_start_note_placed() {
    with_store(|store| store.wrap_up.mark_start_note_placed());
}

pub fn continue_after_wrap_up_at() -> Option<(f64, &'static str)> {
    with_store(|store| store.wrap_up.continue_after_wrap_up_at(now_ms()))
}

pub fn grace_subagent_note_due() -> bool {
    with_store(|store| store.wrap_up.subagent_note_due(now_ms()))
}

fn take_near_limit_hint() -> bool {
    with_store(|store| std::mem::take(&mut store.near_limit_hint)) && !crate::usage_limits::low_priority::active()
}

pub fn window_surpassed(window: &str) -> Option<f64> {
    let index = WINDOWS.iter().position(|(name, _)| *name == window)?;
    with_store(|store| {
        store.levels_surpassed[index]
            .or_else(|| store.current_windows(now_ms())[index].as_ref().and_then(|seen| seen.surpassed))
    })
}

pub fn account_epoch() -> u64 {
    with_store(|store| store.epoch)
}

const WRAP_UP: &str = "[Usage limit reached \u{2014} grace window active. Wrap up: finish or checkpoint; don't start subagents or long work.]";
const NEXT_STEPS: &str = "[Usage limit reached \u{2014} grace window active. Checkpoint now: finish the current step, then list up to 3 short bullets of the most impactful remaining work. Don't start subagents or long-running work.]";
const NEAR_LIMIT_NOTE: &str = "[Usage limit approaching. Checkpoint now: finish the current step, then list up to 3 short bullets of the most impactful remaining work. Don't start subagents or long-running work.]";
pub const NEAR_LIMIT_NOTICE: &str = "Approaching your 5-hour usage limit \u{2014} Claude will wrap up the current step.";

const MODE_GATE: &str = "tengu_lantern_wick_mode";
const TEXT_GATE: &str = "tengu_lantern_wick_text";
const RELEASE_GATE: &str = "tengu_lantern_wick_release";
const BRAID_GATE: &str = "tengu_lantern_wick_braid";
const BRAID_TEXT_GATE: &str = "tengu_lantern_wick_braid_text";
const BRAID_RELEASE_GATE: &str = "tengu_lantern_wick_braid_release";
const TEXT_BY_MODEL_GATE: &str = "tengu_lantern_wick_text_by_model";
const RELEASE_BY_MODEL_GATE: &str = "tengu_lantern_wick_release_by_model";
const NEAR_LIMIT_GATE: &str = "tengu_vellum_anchor";

static PLACED_NOTES: Mutex<Vec<(String, &'static str)>> = Mutex::new(Vec::new());

fn gate_true(name: &str) -> bool {
    crate::config::growthbook_feature(name) == Some(Value::Bool(true))
}

fn gate_value(name: &str) -> Value {
    crate::config::growthbook_feature(name).unwrap_or(Value::String(String::new()))
}

fn by_model(by_model: &str, gate: &str, model: &str) -> Value {
    if let Some(Value::Object(texts)) = crate::config::growthbook_feature(by_model) {
        let canonical = crate::model::canonical(model);
        if let Some(text) = [model, canonical.as_str(), "default"].iter().find_map(|key| texts.get(*key).filter(|value| value.is_string())) {
            return text.clone();
        }
    }
    gate_value(gate)
}

fn wrap_up_mode(value: &Value) -> &'static str {
    match value.as_str().map(|mode| mode.trim().to_lowercase()).as_deref() {
        Some("wrap-up") => "wrap-up",
        Some("next-steps") => "next-steps",
        _ => "off",
    }
}

fn served_text_clean(text: &str) -> Option<String> {
    const LIMIT: usize = 2000;
    const BRACKETS_LT: &str = "\u{2C2}\u{1438}\u{16B2}\u{2039}\u{226E}\u{227A}\u{2280}\u{22D6}\u{2329}\u{276C}\u{276E}\u{2770}\u{27E8}\u{2991}\u{2993}\u{29FC}\u{2A79}\u{2AA6}\u{3008}\u{FE3F}\u{FE64}\u{FF1C}\u{1D236}\u{226A}\u{22D8}\u{2AA1}\u{2AF7}\u{27EA}\u{FE3D}";
    const BRACKETS_GT: &str = "\u{2C3}\u{1433}\u{203A}\u{226F}\u{227B}\u{2281}\u{22D7}\u{232A}\u{276D}\u{276F}\u{2771}\u{27E9}\u{2992}\u{2994}\u{29FD}\u{2A7A}\u{2AA7}\u{3009}\u{FE40}\u{FE65}\u{FF1E}\u{16F3F}\u{1D237}\u{226B}\u{22D9}\u{2AA2}\u{2AF8}\u{27EB}\u{FE3E}";
    if text.encode_utf16().count() > LIMIT {
        return None;
    }
    // `\p{Cs}` is left out: a Rust string holds no surrogates, and the
    // regex crate rejects the class.
    let hidden = regex::Regex::new(r"[\p{Cf}\p{Co}\p{Cn}\p{Default_Ignorable_Code_Point}\u{2800}]").ok()?;
    let symbol = regex::Regex::new(r"[\p{Sm}\p{Sk}\p{So}]").ok()?;
    let open = regex::Regex::new(r"\p{Ps}").ok()?;
    let close = regex::Regex::new(r"\p{Pe}").ok()?;
    let drawing = |c: char| {
        matches!(c as u32, 0x2F9..=0x2FC | 0x230C..=0x230F | 0x231C..=0x231F | 0x239B..=0x23CC | 0x23DC..=0x23E1
            | 0x2E00..=0x2E0D | 0x2E1C | 0x2E1D | 0x2500..=0x257F)
    };
    let normalized = crate::unicode_norm::nfkc(&hidden.replace_all(text, ""));
    let mut buffer = [0u8; 4];
    let spaced: String = normalized
        .chars()
        .map(|c| {
            let control = (c as u32) <= 0x1f || (0x7f..=0x9f).contains(&(c as u32)) || c == '\u{2028}' || c == '\u{2029}';
            if control || drawing(c) || (!c.is_ascii() && symbol.is_match(c.encode_utf8(&mut buffer))) { ' ' } else { c }
        })
        .collect();
    // `/\s+/g → " "`: runs collapse; the final trim takes the ends.
    let collapsed = spaced.split_whitespace().collect::<Vec<_>>().join(" ");
    let plain: String = collapsed
        .chars()
        .map(|c| {
            let text = c.encode_utf8(&mut buffer);
            if BRACKETS_LT.contains(c) {
                '<'
            } else if BRACKETS_GT.contains(c) {
                '>'
            } else if !matches!(c, '(' | '{' | '\u{201A}' | '\u{201E}' | '\u{2E42}') && open.is_match(text) {
                '('
            } else if !matches!(c, ')' | '}') && close.is_match(text) {
                ')'
            } else {
                c
            }
        })
        .collect();
    let escaped = plain.replace('<', "&lt;").replace('>', "&gt;");
    (!escaped.is_empty() && escaped.encode_utf16().count() <= LIMIT).then_some(escaped)
}

fn cleans_served_texts() -> bool {
    crate::config::growthbook_feature("bot_protected_tengu_hazy_waterfall") != Some(Value::Bool(false))
}

fn served_note(value: &Value) -> Option<String> {
    if cleans_served_texts() {
        return value.as_str().and_then(served_text_clean).map(|text| format!("[{text}]"));
    }
    let text = value.as_str().map(str::trim).unwrap_or_default();
    (!text.is_empty()).then(|| format!("[{text}]"))
}

fn served_release(value: &Value) -> String {
    served_note(value).unwrap_or_default()
}

pub fn latest_note(messages: &[crate::api::Message]) -> Option<&'static str> {
    let placed = PLACED_NOTES.lock().unwrap_or_else(|error| error.into_inner());
    if placed.is_empty() {
        return None;
    }
    messages.iter().rev().filter(|message| message.role == "user").find_map(|message| {
        let [crate::api::ContentBlock::Text { text, .. }] = message.content.as_slice() else { return None };
        placed.iter().rev().find(|(placed, _)| placed == text).map(|(_, kind)| *kind)
    })
}

pub fn placed_note_kind(text: &str) -> Option<&'static str> {
    let placed = PLACED_NOTES.lock().unwrap_or_else(|error| error.into_inner());
    placed.iter().rev().find(|(placed, _)| placed == text).map(|(_, kind)| *kind)
}

#[derive(Debug, Clone, Copy)]
pub struct NoteTurn<'a> {
    pub main: bool,
    pub subagent: bool,
    pub depth: usize,
    pub continues_interrupted: bool,
    pub model: &'a str,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Notes {
    pub notes: Vec<(String, &'static str)>,
    pub notices: Vec<String>,
}

pub fn turn_notes(turn: NoteTurn, latest: Option<&'static str>) -> Notes {
    let mut out = Notes::default();
    if !(turn.main || turn.subagent) {
        return out;
    }
    if turn.main && turn.depth == 0 {
        grace_main_turn_started();
    }
    let taken = turn.main && turn.depth > 0 && take_grace_turn_note();
    let due = if turn.main {
        taken
    } else {
        grace_subagent_note_due() && gate_true(BRAID_GATE) && latest != Some("wrap_up")
    };
    let mut placed = false;
    if due {
        let custom = (if turn.main { None } else { served_note(&gate_value(BRAID_TEXT_GATE)) })
            .or_else(|| served_note(&by_model(TEXT_BY_MODEL_GATE, TEXT_GATE, turn.model)));
        let mode = if custom.is_some() { "custom" } else { wrap_up_mode(&gate_value(MODE_GATE)) };
        if mode != "off" {
            let text = custom.unwrap_or_else(|| if mode == "next-steps" { NEXT_STEPS } else { WRAP_UP }.to_string());
            out.notes.push((text, "wrap_up"));
            placed = true;
            if turn.main {
                grace_start_note_placed();
            }
        }
    }
    let zone = if turn.main { None } else { grace_zone() };
    let covered = zone.as_ref().is_some_and(|zone| zone.extra_usage_status.is_none());
    let release = if turn.main {
        let latest = if turn.depth == 0 { latest } else { None };
        !covered && !turn.continues_interrupted && matches!(latest, Some("wrap_up" | "near_limit"))
    } else {
        !covered && latest == Some("wrap_up") && gate_true(BRAID_GATE)
    };
    if release {
        let own = if turn.main { String::new() } else { served_release(&gate_value(BRAID_RELEASE_GATE)) };
        let text = if own.is_empty() { served_release(&by_model(RELEASE_BY_MODEL_GATE, RELEASE_GATE, turn.model)) } else { own };
        if !text.is_empty() {
            out.notes.push((text, "release"));
        }
    }
    if turn.main && turn.depth > 0 && take_near_limit_hint() && gate_true(NEAR_LIMIT_GATE) {
        out.notices.push(NEAR_LIMIT_NOTICE.to_string());
        if !placed {
            out.notes.push((NEAR_LIMIT_NOTE.to_string(), "near_limit"));
        }
    }
    out
}

pub fn place_turn_notes(messages: &mut Vec<crate::api::Message>, turn: NoteTurn) -> Vec<String> {
    let notes = turn_notes(turn, latest_note(messages));
    if !notes.notes.is_empty() {
        let mut placed = PLACED_NOTES.lock().unwrap_or_else(|error| error.into_inner());
        for (text, kind) in notes.notes {
            placed.retain(|(known, _)| *known != text);
            placed.push((text.clone(), kind));
            messages.push(crate::api::Message::user(text));
        }
    }
    notes.notices
}

const WARNING_FLOOR: f64 = 0.7;

fn account_field(name: &str) -> Option<Value> {
    crate::config::global_oauth_account().and_then(|account| account.get(name).cloned())
}

fn extra_usage_enabled() -> bool {
    account_field("hasExtraUsageEnabled") == Some(Value::Bool(true))
}

pub fn member_with_credits() -> bool {
    let plan = crate::usage_credits::plan();
    matches!(plan.as_deref(), Some("team" | "enterprise"))
        && extra_usage_enabled()
        && !crate::usage_credits::manages_own_credits(plan.as_deref())
}

fn threshold_percent(threshold: Option<f64>) -> Option<u32> {
    let threshold = threshold.filter(|value| value.is_finite() && *value > 0.0 && *value < 1.0)?;
    Some(((threshold * 1e4).round() / 100.0).floor().min(99.0) as u32)
}

fn warning_window_name(window: &str) -> Option<&'static str> {
    Some(match window {
        "five_hour" => "5-hour limit",
        "seven_day" => "weekly limit",
        "seven_day_opus" => "Opus limit",
        "seven_day_sonnet" => "Sonnet limit",
        "seven_day_overage_included" => "Fable limit",
        _ => return None,
    })
}

fn upgrade_offered() -> bool {
    !gate_true("tengu_idle_amber_finch")
        && !crate::env_registry::env_bool("DISABLE_UPGRADE_COMMAND")
        && crate::usage_credits::plan().as_deref() != Some("enterprise")
}

fn cap_url() -> &'static str {
    let organization = crate::usage_credits::organization_plan();
    let single_seat = account_field("singleSeatTeam") == Some(Value::Bool(true));
    if organization && !single_seat { ADMIN_URL } else { PERSONAL_URL }
}

fn limit_action(window: Option<&str>) -> Option<String> {
    let plan = crate::usage_credits::plan();
    let extra = extra_usage_enabled();
    let manages = crate::usage_credits::manages_own_credits(plan.as_deref());
    let credits = crate::usage_credits::enabled();
    match plan.as_deref() {
        Some("team" | "enterprise") => {
            if !extra && credits {
                return Some(if manages {
                    "Run /usage-credits to turn on usage credits for your org"
                } else {
                    "Run /usage-credits to ask your admin for more"
                }
                .to_string());
            }
            if extra && window == Some("overage") {
                if credits {
                    return Some(if manages { "Run /usage-credits to raise the cap" } else { "Run /usage-credits to ask your admin for more" }.to_string());
                }
                return Some(if manages { format!("Raise the cap at {}", cap_url()) } else { "Ask your admin for more".to_string() });
            }
            None
        }
        Some("max") if crate::oauth::load().and_then(|stored| stored.rate_limit_tier).as_deref() == Some("default_claude_max_20x") => {
            (!extra && credits).then(|| "/usage-credits to keep using Claude Code".to_string())
        }
        Some("pro" | "max") if window == Some("five_hour") && !extra && upgrade_offered() => {
            Some("/upgrade to keep using Claude Code".to_string())
        }
        _ => None,
    }
}

fn window_warning(limits: &Limits) -> Option<String> {
    let window = limits.rate_limit_type.as_deref()?;
    let overage = window == "overage";
    let used = limits.utilization.filter(|value| *value != 0.0 && !value.is_nan()).map(|value| {
        let percent = (value * 1000.0).round() / 10.0;
        (if overage { percent } else { percent.min(100.0) }).floor()
    });
    let usage_based = usage_based();
    let member = member_with_credits();
    let name = match window {
        "overage" if usage_based => if used.is_some() { "usage" } else { "usage limit" },
        "overage" if member => "monthly spend limit",
        "overage" => if used.is_some() { "usage credits" } else { "usage credit limit" },
        other => warning_window_name(other).unwrap_or("null"),
    };
    let reset = limits.resets_at.filter(|_| !(overage && usage_based)).and_then(|at| reset_with_zone(Some(at)));
    let action = if member { None } else { limit_action(Some(window)) };
    let head = match (used, threshold_percent(limits.surpassed_threshold)) {
        (Some(used), _) => format!("You've used {used}% of your {name}"),
        (None, Some(over)) => format!("Over {over}% of your {name} used"),
        (None, None) => format!("Approaching {name}"),
    };
    let mut parts = vec![head];
    parts.extend(reset.map(|at| format!("resets {at}")));
    parts.extend(action);
    Some(parts.join(" \u{b7} "))
}

fn window_warning_due(limits: &Limits, member: bool) -> bool {
    if limits.utilization.or(limits.surpassed_threshold).is_some_and(|value| value < WARNING_FLOOR) {
        return false;
    }
    if !member {
        return true;
    }
    if limits.rate_limit_type.as_deref() == Some("overage") {
        return limits.overage_in_use;
    }
    // The account setting can stay enabled after a member or org hits a cap.
    limits.overage_status.as_deref() == Some("rejected") || limits.overage_disabled_reason.is_some()
}

pub fn warning_text(limits: &Limits, overage_surpassed: Option<f64>) -> Option<String> {
    if limits.is_using_overage {
        if limits.overage_status.as_deref() != Some("allowed_warning") {
            return None;
        }
        let limit = if usage_based() { "usage limit" } else { "usage credit limit" };
        return Some(match threshold_percent(overage_surpassed) {
            Some(over) => format!("Over {over}% of your {limit} used"),
            None => format!("You're close to your {limit}"),
        });
    }
    if limits.status != "allowed_warning" || !window_warning_due(limits, member_with_credits()) {
        return None;
    }
    window_warning(limits)
}

pub fn runway_hint(limits: &Limits, model: &str, effort: Option<&str>) -> Option<(&'static str, &'static str)> {
    if crate::usage_credits::plan().as_deref() != Some("pro") || limits.rate_limit_type.as_deref() != Some("seven_day") {
        return None;
    }
    if model.contains("fable") {
        return Some(("model", "try /model opus \u{b7} more runway"));
    }
    if model.contains("opus") {
        return Some(("model", "try /model sonnet \u{b7} ~2\u{d7} runway"));
    }
    if !crate::model::supports_effort(model) {
        return None;
    }
    matches!(effort, Some("high" | "xhigh" | "max")).then_some(("effort", "try /effort medium"))
}

pub fn credits_warn_in_grace() -> bool {
    crate::tips::provider() == "firstParty"
        && gate_true("tengu_buzzing_kahn")
        && gate_true("tengu_lantern_spool")
        && crate::config::read_global_root().get("cachedExtraUsageDisabledReason") == Some(&Value::Null)
}

pub fn five_hour_warning_quiet() -> bool {
    gate_true("tengu_cosmic_lake")
}

pub fn observe_rejection(headers: &HeaderMap, body: &Value, subscriber: bool, main_thread: bool) -> bool {
    if !subscriber {
        return false;
    }
    let at = now_ms();
    let Some(refused) = with_store(|store| store.observe_rejection(headers, body, at)) else { return false };
    crate::auto_resume::on_quota_rejected(&refused, main_thread);
    with_store(|store| {
        let reannounce = store.reannounce(&refused, at);
        if !store.holds(&refused) {
            store.emit(refused);
            return true;
        }
        reannounce
    })
}

pub fn raw_windows() -> Vec<(&'static str, f64, f64)> {
    let now = now_ms();
    with_store(|store| {
        WINDOWS
            .iter()
            .zip(store.raw)
            .filter_map(|((window, _), pair)| pair.filter(|pair| running(*pair, now)).map(|(u, r)| (*window, u, r)))
            .collect()
    })
}

pub fn current_windows() -> Vec<(&'static str, f64, f64)> {
    let now = now_ms();
    with_store(|store| {
        WINDOWS
            .iter()
            .zip(store.current_windows(now))
            .filter_map(|((window, _), seen)| seen.map(|seen| (*window, seen.utilization, seen.resets_at)))
            .collect()
    })
}

pub fn last_applied_ms() -> f64 {
    with_store(|store| store.last_applied_ms)
}

pub fn event_info(limits: &Limits) -> Option<Value> {
    let account = crate::config::global_oauth_account();
    let now = now_ms();
    let zone = if limits.grace_active { grace_zone() } else { None };
    let mut info = event_info_at(limits, now, zone.as_ref(), &raw_windows(), account.as_ref(), crate::runtime_env::var_os("CLAUDE_CODE_OAUTH_TOKEN").is_some())?;
    if limits.status == "rejected" {
        crate::offer_store::ask_for_banner(limits);
        if let (Some(offer), Some(object)) = (crate::offer_store::frame_offer(), info.as_object_mut()) {
            object.insert("usageCreditOffer".into(), offer);
        }
    }
    Some(info)
}

fn event_info_at(
    limits: &Limits,
    now_ms: f64,
    zone: Option<&GraceZone>,
    windows: &[(&'static str, f64, f64)],
    account: Option<&Value>,
    oauth_token_env: bool,
) -> Option<Value> {
    if limits.expired(now_ms) {
        return None;
    }
    // A fast start to the week is not a limit warning. Phone clients
    // also read the top-level status through the bridge's compact metadata.
    let early = limits.status == "allowed_warning" && !window_warning_due(limits, false);
    let mut info = Map::new();
    info.insert("status".into(), if early { json!("allowed") } else { json!(limits.status) });
    if early && limits.rate_limit_type.as_deref() == Some("seven_day") {
        info.insert("fastPace".into(), json!("seven_day"));
    }
    if let Some(at) = limits.resets_at {
        info.insert("resetsAt".into(), js_value(at));
    }
    if let Some(kind) = &limits.rate_limit_type {
        info.insert("rateLimitType".into(), json!(kind));
    }
    if let Some(utilization) = limits.utilization {
        info.insert("utilization".into(), js_value(utilization));
    }
    // The window's overage status stands in for a missing one, short of a
    // refusal.
    let overage_status = limits.overage_status.as_deref().or_else(|| {
        zone.filter(|_| limits.status != "rejected").and_then(|zone| zone.extra_usage_status.as_deref())
    });
    if let Some(status) = overage_status {
        info.insert("overageStatus".into(), json!(status));
    }
    if let Some(at) = limits.overage_resets_at {
        info.insert("overageResetsAt".into(), js_value(at));
    }
    if let Some(reason) = &limits.overage_disabled_reason {
        let reason = if reason == "org_spend_cap_reached" { "org_level_disabled_until" } else { reason };
        info.insert("overageDisabledReason".into(), json!(reason));
    }
    if let Some(scope) = limits.overage_scope.as_deref().filter(|scope| *scope != "organization") {
        info.insert("limitScope".into(), json!(scope));
    }
    info.insert("isUsingOverage".into(), json!(limits.is_using_overage));
    let usage_based = account.and_then(|record| record.get("billingType")).and_then(Value::as_str) == Some("usage_based");
    if limits.overage_in_use && !usage_based {
        info.insert("overageInUse".into(), json!(true));
    }
    if let Some(threshold) = limits.surpassed_threshold {
        info.insert("surpassedThreshold".into(), js_value(threshold));
    }
    if zone.is_some() {
        info.insert("rateLimitGraceActive".into(), json!(true));
    }
    if let Some(utilization) = limits.overage_period_monthly {
        info.insert("overagePeriodMonthly".into(), json!({"utilization": js_value(utilization)}));
    }
    if let Some(utilization) = limits.overage_period_channel {
        info.insert("overagePeriodChannel".into(), json!({"utilization": js_value(utilization)}));
    }
    if let Some(code) = &limits.error_code {
        info.insert("errorCode".into(), json!(code));
    }
    if let Some(can) = limits.can_user_purchase_credits {
        info.insert("canUserPurchaseCredits".into(), json!(can));
    }
    if let Some(has) = limits.has_chargeable_saved_payment_method {
        info.insert("hasChargeableSavedPaymentMethod".into(), json!(has));
    }
    let windows: Map<String, Value> = windows
        .iter()
        .filter(|(window, ..)| *window != "overage")
        .map(|(window, utilization, at)| {
            ((*window).to_string(), json!({"utilization": js_value(*utilization), "resetsAt": js_value(*at)}))
        })
        .collect();
    if !windows.is_empty() {
        info.insert("unifiedWindows".into(), Value::Object(windows));
    }
    if !early && limits.status == "allowed_warning" && limits.rate_limit_type.as_deref() != Some("overage") && !oauth_token_env {
        if let Some(enabled) = account.and_then(|record| record.get("hasExtraUsageEnabled")) {
            info.insert("overageEnabled".into(), enabled.clone());
        }
    }
    Some(Value::Object(info))
}

pub fn metadata_info(event: &Value) -> Value {
    json!({
        "status": event["status"],
        "resetsAt": event.get("resetsAt").cloned().unwrap_or(Value::Null),
        "rateLimitType": event.get("rateLimitType").cloned().unwrap_or(Value::Null),
        "isUsingOverage": event.get("isUsingOverage").cloned().unwrap_or(json!(false)),
    })
}

pub fn bridge_infos() -> (Option<Value>, Value) {
    let event = event_info(&current());
    let metadata = event.as_ref().map_or(Value::Null, metadata_info);
    (event, metadata)
}

pub fn reset_time(seconds: f64, zone: bool, hours: bool, date: bool) -> Option<String> {
    use chrono::{Datelike, TimeZone, Timelike};
    if seconds == 0.0 || !seconds.is_finite() {
        return None;
    }
    let at = chrono::Local.timestamp_millis_opt((seconds * 1000.0) as i64).single()?;
    let now = chrono::Local::now();
    let ahead_hours = (at.timestamp_millis() - now.timestamp_millis()) as f64 / 3_600_000.0;
    let clock = || {
        let hour = match at.hour() % 12 {
            0 => 12,
            hour => hour,
        };
        let minutes = if at.minute() == 0 { String::new() } else { format!(":{:02}", at.minute()) };
        let meridiem = if at.hour() < 12 { "am" } else { "pm" };
        format!("{hour}{minutes}{meridiem}")
    };
    let mut text = if date || ahead_hours > 24.0 {
        let mut text = at.format("%b %-d").to_string();
        if at.year() != now.year() {
            text.push_str(&format!(", {}", at.year()));
        }
        if hours {
            text.push_str(&format!(", {}", clock()));
        }
        text
    } else {
        clock()
    };
    if zone {
        text.push_str(&format!(" ({})", crate::usage_credits::local_zone_name()));
    }
    Some(text)
}

fn reset_with_zone(seconds: Option<f64>) -> Option<String> {
    reset_time(seconds?, true, true, false)
}

pub fn limit_name(window: &str) -> Option<&'static str> {
    Some(match window {
        "five_hour" => "5-hour limit",
        "seven_day" => "weekly limit",
        "seven_day_opus" => "Opus limit",
        "seven_day_sonnet" => "Sonnet limit",
        "seven_day_overage_included" => "Fable limit",
        "overage" => "usage credit limit",
        _ => return None,
    })
}

fn sonnet_limit_name() -> &'static str {
    match crate::usage_credits::plan().as_deref() {
        Some("pro" | "enterprise") => "weekly limit",
        _ => "Sonnet limit",
    }
}

fn usage_based() -> bool {
    crate::config::global_oauth_account()
        .and_then(|account| account.get("billingType").and_then(Value::as_str).map(str::to_string))
        .as_deref()
        == Some("usage_based")
}

fn progress_saved() -> bool {
    crate::config::growthbook_feature("tengu_vellum_anchor") == Some(Value::Bool(true))
}

fn ask_admin() -> String {
    if crate::usage_credits::enabled() {
        " \u{b7} run /usage-credits to ask your admin for a higher limit".into()
    } else {
        " \u{b7} ask your admin for a higher limit".into()
    }
}

fn hit(limit: &str, tail: &str, saved: bool) -> String {
    let saved = if saved { " \u{b7} progress saved" } else { "" };
    format!("You've hit your {limit}{tail}{saved}")
}

fn window_reset(limits: &Limits) -> Option<(&'static str, String)> {
    let reset = reset_with_zone(limits.resets_at)?;
    let name = match limits.rate_limit_type.as_deref()? {
        window @ ("five_hour" | "seven_day" | "seven_day_opus" | "seven_day_overage_included") => limit_name(window)?,
        "seven_day_sonnet" => sonnet_limit_name(),
        _ => return None,
    };
    Some((name, reset))
}

fn pool_reset(limits: &Limits) -> Option<String> {
    if limits.overage_scope.as_deref() != Some("group_pool") || !matches!(limits.rate_limit_type.as_deref(), None | Some("overage")) {
        return None;
    }
    let at = limits.overage_resets_at.filter(|at| *at != 0.0 && !at.is_nan() && at * 1000.0 > now_ms())?;
    reset_with_zone(Some(at))
}

fn raise_at(manages: bool) -> String {
    if crate::usage_limits::hosted() {
        return if manages { " \u{b7} manage it in admin settings on the web".into() } else { String::new() };
    }
    if manages {
        format!(" \u{b7} raise it at {ADMIN_URL}")
    } else {
        format!(" \u{b7} ask your admin to raise it at {ADMIN_URL}")
    }
}

pub fn refusal_line(limits: &Limits) -> Option<String> {
    (limits.status == "rejected" && !limits.is_using_overage).then(|| limit_line(limits))
}

#[derive(Clone, Copy, Debug)]
pub struct Continuation {
    pub non_interactive: bool,
    pub manages: bool,
    pub hosted: bool,
    pub credits_command: bool,
    pub desktop_agent: bool,
    pub slash_off: bool,
    pub held: bool,
    pub organization: bool,
    pub cap_url: &'static str,
    pub picker: Option<&'static str>,
}

impl Continuation {
    pub fn now(non_interactive: bool, desktop_agent: bool, slash_off: bool, picker: Option<&'static str>) -> Continuation {
        let plan = crate::usage_credits::plan();
        Continuation {
            non_interactive,
            manages: crate::usage_credits::manages_own_credits(plan.as_deref()),
            hosted: crate::usage_limits::hosted(),
            credits_command: crate::usage_credits::enabled(),
            desktop_agent,
            slash_off,
            held: crate::auto_resume::host_blocks(),
            organization: matches!(plan.as_deref(), Some("team" | "enterprise")),
            cap_url: cap_url(),
            picker,
        }
    }

    fn manages_here(&self) -> bool {
        self.manages && !self.hosted
    }

    fn commands(&self) -> bool {
        (!self.non_interactive || self.desktop_agent) && !self.slash_off
    }

    fn credits_command_name(&self) -> Option<&'static str> {
        (self.credits_command && !self.desktop_agent).then_some("/usage-credits")
    }
}

pub fn fable_limit_continuation(named: &Limits, line: &str, upgrade_paths: Option<&[String]>, window_rejected: bool, c: &Continuation) -> String {
    if named.rate_limit_type.as_deref() != Some("seven_day_overage_included") || !names_limit(line) || window_rejected {
        return String::new();
    }
    let pooled = named.overage_scope.as_deref() == Some("group_pool")
        || named.overage_disabled_reason.as_deref().is_some_and(|reason| ORG_REFUSALS.contains(&reason));
    let manage = c.manages_here() && !pooled && upgrade_paths.is_none_or(|paths| paths.iter().any(|path| path == "overage"));
    if c.non_interactive {
        let url = if manage { format!(", or manage usage credits at {},", c.cap_url) } else { String::new() };
        return format!(". Switch to another model{url} to continue.");
    }
    if !c.held || !c.commands() {
        return String::new();
    }
    if manage && c.credits_command {
        ". Run /usage-credits to continue or switch models with /model.".into()
    } else {
        ". /model to switch models.".into()
    }
}

fn names_limit(line: &str) -> bool {
    const LIMITS: [&str; 12] = [
        "You've hit your",
        "You've reached your",
        "You're out of usage credits",
        "Your org is out of usage \u{b7} add funds to continue",
        "Your org is out of usage \u{b7} contact your admin",
        "Your seat type doesn't include usage credits",
        "Your seat type doesn't include usage",
        "Your usage allocation has been disabled by your admin",
        "Your group's usage limit is set to $0",
        "Fable 5 requires usage credits",
        "You're out of extra usage",
        "Your seat type doesn't include extra usage",
    ];
    static CREDITS: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"^(?:Fable|Haiku|Mythos|Opus|Sonnet)(?: [^\x{B7}\n]{1,40})? requires usage credits\.").unwrap()
    });
    LIMITS.iter().any(|prefix| line.starts_with(prefix)) || CREDITS.is_match(line)
}

pub fn credits_model_refusal(reason: Option<&str>, model: &str, named: Option<&Limits>, c: &Continuation) -> String {
    let scope = named.and_then(|named| named.overage_scope.as_deref());
    let requires = format!("{model} requires usage credits.");
    let pool = match named.and_then(pool_reset) {
        Some(at) => format!("You've hit your {}. It resets {at}.", crate::usage_limits::admin_request::POOL_BUDGET),
        None => format!("You've hit your {}.", crate::usage_limits::admin_request::POOL_BUDGET),
    };
    let spend = if scope == Some("channel") { "You've hit your channel's monthly spend limit." } else { "You've hit your monthly spend limit." };
    if c.non_interactive {
        let url = if c.manages_here() { format!(", or manage usage credits at {},", c.cap_url) } else { String::new() };
        if scope == Some("group_pool") {
            return format!("{pool} Switch to another model{url} to continue.");
        }
        return match reason {
            Some("out_of_credits") => format!("You're out of usage credits. Switch to another model{url} to continue."),
            Some("org_spend_cap_reached" | "org_level_disabled_until") => format!("{spend} Switch to another model{url} to continue."),
            _ => format!("{requires} Switch to another model{url} to continue."),
        };
    }
    let command = c.manages_here() && c.credits_command;
    if scope == Some("group_pool") {
        return if command {
            format!("{pool} Run /usage-credits to raise it and keep using {model} or switch models to continue this chat.")
        } else {
            format!("{pool} /model to switch models.")
        };
    }
    match reason {
        Some("out_of_credits") if command => format!("You're out of usage credits. Run /usage-credits to keep using {model} or /model to switch models."),
        Some("out_of_credits") => "You're out of usage credits. /model to switch models.".into(),
        Some("org_spend_cap_reached" | "org_level_disabled_until") if command => {
            format!("{spend} Run /usage-credits to manage your limit and keep using {model} or switch models to continue this chat.")
        }
        Some("org_spend_cap_reached" | "org_level_disabled_until") => format!("{spend} /model to switch models."),
        _ if command => format!("{requires} Run /usage-credits to continue or switch models with /model."),
        _ => format!("{requires} /model to switch models."),
    }
}

pub fn long_context_refusal(c: &Continuation) -> String {
    let takes_effect = if c.non_interactive { "they take effect in a new session" } else { "they take effect after you restart Claude Code" };
    let way = match (c.commands(), c.credits_command_name(), c.picker) {
        (true, Some(command), picker) => {
            format!("run {command} to turn them on ({takes_effect}){}", picker.map(|picker| format!(", or {picker} to switch to standard context")).unwrap_or_default())
        }
        (true, None, Some(picker)) => format!("run {picker} to switch to standard context"),
        _ => {
            let turn_on = if c.hosted {
                if c.cap_url == ADMIN_URL { "an admin can turn on usage credits in admin settings on the web".to_string() } else { "see Usage in Settings".to_string() }
            } else if c.desktop_agent && c.organization {
                if c.manages { format!("turn on usage credits at {}", c.cap_url) } else { "ask your admin to turn on usage credits".to_string() }
            } else {
                format!("turn on usage credits at {PERSONAL_URL}")
            };
            format!("{turn_on} ({takes_effect}){}", c.picker.map(|picker| format!(", or use {picker} to switch to standard context")).unwrap_or_default())
        }
    };
    format!("API Error: Usage credits required for 1M context \u{b7} {way}")
}

pub const STANDARD_WINDOW: u64 = 200_000;

#[cfg(not(test))]
static LONG_CONTEXT_CLAMPED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

// Each test thread keeps a latch of its own, so a test that trips it never
// shrinks the window another test running beside it reads.
#[cfg(test)]
thread_local! {
    static LONG_CONTEXT_CLAMPED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

pub fn long_context_clamped() -> bool {
    #[cfg(not(test))]
    return LONG_CONTEXT_CLAMPED.load(std::sync::atomic::Ordering::SeqCst);
    #[cfg(test)]
    return LONG_CONTEXT_CLAMPED.with(std::cell::Cell::get);
}

pub fn clamp_long_context() -> bool {
    #[cfg(not(test))]
    return !LONG_CONTEXT_CLAMPED.swap(true, std::sync::atomic::Ordering::SeqCst);
    #[cfg(test)]
    return !LONG_CONTEXT_CLAMPED.with(|latch| latch.replace(true));
}

pub fn credits_held_window(window: u64) -> u64 {
    if !long_context_clamped() || window <= STANDARD_WINDOW {
        return window;
    }
    let sized = crate::config::env_flag("DISABLE_COMPACT") == Some(true)
        && crate::env_registry::env_int("CLAUDE_CODE_MAX_CONTEXT_TOKENS").is_some_and(|value| value > 0);
    if sized { window } else { STANDARD_WINDOW }
}

fn limit_line(e: &Limits) -> String {
    let usage = usage_based();
    let manages = crate::usage_credits::manages_own_credits(crate::usage_credits::plan().as_deref());
    let contact = if manages { "" } else { " \u{b7} contact your admin to increase it" };
    let reset = reset_with_zone(e.resets_at);
    let overage_reset = reset_with_zone(e.overage_resets_at);
    let resets = reset.as_ref().map(|at| format!(" \u{b7} resets {at}")).unwrap_or_default();
    let saved = progress_saved();
    let window_line = || match e.rate_limit_type.as_deref() {
        Some("seven_day_sonnet") => Some(hit(sonnet_limit_name(), &resets, saved)),
        Some(window @ ("five_hour" | "seven_day" | "seven_day_opus")) => Some(hit(limit_name(window)?, &resets, saved)),
        Some("seven_day_overage_included") => Some(hit("Fable limit", &resets, false)),
        _ => None,
    };
    let windowed = matches!(
        e.rate_limit_type.as_deref(),
        Some("five_hour" | "seven_day" | "seven_day_opus" | "seven_day_sonnet" | "seven_day_overage_included")
    );
    let org_refusal = e.overage_disabled_reason.as_deref().is_some_and(|reason| ORG_REFUSALS.contains(&reason));
    if !usage && e.overage_disabled_reason.is_some() && windowed && !org_refusal {
        if let Some(line) = window_line() {
            return line;
        }
    }
    if e.overage_scope.as_deref() == Some("group_pool") {
        let left = window_reset(e).map(|(name, at)| format!(" \u{b7} your {name} resets {at}")).unwrap_or_default();
        let resets = pool_reset(e).map(|at| format!(" \u{b7} resets {at}")).unwrap_or_default();
        return hit(crate::usage_limits::admin_request::POOL_BUDGET, &format!("{resets}{}{left}", raise_at(manages)), false);
    }
    if !usage && org_refusal {
        let capped = e.overage_disabled_reason.as_deref() == Some("org_spend_cap_reached");
        let left = window_reset(e).map(|(name, at)| format!(" \u{b7} your {name} resets {at}")).unwrap_or_default();
        if e.overage_scope.as_deref() == Some("channel") {
            return hit(
                "channel's monthly spend limit",
                &format!(" \u{b7} an org owner or channel manager can raise it in the channel's Claude settings{left}"),
                false,
            );
        }
        if crate::usage_credits::organization_plan() {
            let raise = if manages && crate::usage_limits::hosted() {
                " \u{b7} manage it in admin settings on the web".to_string()
            } else if manages {
                if crate::usage_credits::enabled() {
                    format!(" \u{b7} run /usage-credits to raise it, or visit {ADMIN_URL}")
                } else {
                    format!(" \u{b7} visit {ADMIN_URL} to raise it")
                }
            } else {
                ask_admin()
            };
            return hit(if capped { SPEND_LIMIT } else { "org's monthly spend limit" }, &format!("{raise}{left}"), false);
        }
        let limit = if manages {
            "monthly spend limit"
        } else if capped {
            SPEND_LIMIT
        } else {
            "org's monthly spend limit"
        };
        let raise = if crate::usage_limits::hosted() {
            String::new()
        } else if manages {
            format!(" \u{b7} raise it at {PERSONAL_URL}")
        } else {
            format!(" \u{b7} ask your admin to raise it at {ADMIN_URL}")
        };
        return hit(limit, &format!("{raise}{left}"), false);
    }
    if e.overage_status.as_deref() == Some("rejected") {
        let when = match (e.resets_at.filter(|at| *at != 0.0 && !at.is_nan()), e.overage_resets_at.filter(|at| *at != 0.0)) {
            (Some(at), Some(overage_at)) => {
                if at < overage_at { reset.as_ref() } else { overage_reset.as_ref() }
            }
            _ => reset.as_ref().or(overage_reset.as_ref()),
        };
        let resets = when.map(|at| format!(" \u{b7} resets {at}")).unwrap_or_default();
        let reason = e.overage_disabled_reason.as_deref();
        if reason == Some("out_of_credits") {
            if usage {
                return if manages {
                    "Your org is out of usage \u{b7} add funds to continue".into()
                } else {
                    "Your org is out of usage \u{b7} contact your admin".into()
                };
            }
            let saved = if !resets.is_empty() && saved { " \u{b7} progress saved" } else { "" };
            return format!("You're out of usage credits{resets}{saved}");
        }
        if org_refusal {
            let at = overage_reset.as_ref().map(|at| format!(" \u{b7} resets {at}")).unwrap_or_default();
            if e.overage_scope.as_deref() == Some("channel") {
                return hit(
                    "channel's monthly usage limit",
                    &format!(" \u{b7} an org owner or channel manager can raise it in the channel's Claude settings{at}"),
                    false,
                );
            }
            let limit = if reason == Some("org_spend_cap_reached") { USAGE_LIMIT } else { "org's monthly usage limit" };
            return hit(limit, &at, false);
        }
        match reason {
            Some("seat_tier_level_disabled" | "seat_tier_zero_credit_limit") => {
                return format!("Your seat type doesn't include {}", if usage { "usage" } else { "usage credits" });
            }
            Some("org_service_level_disabled") => return "This service is disabled for your org".into(),
            Some("member_level_disabled" | "member_zero_credit_limit") => {
                return format!("Your usage allocation has been disabled by your admin{}", ask_admin());
            }
            Some("group_zero_credit_limit") => return format!("Your group's usage limit is set to $0{}", ask_admin()),
            _ => {}
        }
        if usage {
            return hit("usage limit", contact, false);
        }
        return hit("limit", &resets, !resets.is_empty() && saved);
    }
    if windowed {
        if let Some(line) = window_line() {
            return line;
        }
    }
    if usage {
        return hit("usage limit", contact, false);
    }
    hit("usage limit", &resets, !resets.is_empty() && saved)
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW_MS: f64 = 1_793_400_000_000.0;

    fn headers(pairs: &[(&str, &str)]) -> HeaderMap {
        let mut map = HeaderMap::new();
        for (name, value) in pairs {
            map.insert(
                reqwest::header::HeaderName::from_bytes(format!("anthropic-ratelimit-unified-{name}").as_bytes()).unwrap(),
                value.parse().unwrap(),
            );
        }
        map
    }

    fn infos(pairs: &[(&str, &str)], account: Option<Value>) -> (String, String) {
        infos_in(pairs, account, None)
    }

    fn infos_in(pairs: &[(&str, &str)], account: Option<Value>, zone: Option<&GraceZone>) -> (String, String) {
        let mut store = Store::default();
        let headers = headers(pairs);
        let Parsed { base, readings, .. } = parse(&headers, NOW_MS, zone);
        store.stale(NOW_MS);
        store.apply_readings(&readings, &base, NOW_MS, false);
        let limits = store.derive(&base, &readings, NOW_MS, NOW_MS);
        let windows: Vec<_> = WINDOWS
            .iter()
            .zip(store.raw)
            .filter_map(|((window, _), pair)| pair.filter(|pair| running(*pair, NOW_MS)).map(|(u, r)| (*window, u, r)))
            .collect();
        let zone = zone.filter(|_| limits.grace_active);
        let event = event_info_at(&limits, NOW_MS, zone, &windows, account.as_ref(), false);
        let metadata = event.as_ref().map_or(Value::Null, metadata_info);
        (event.map_or("none".into(), |event| event.to_string()), metadata.to_string())
    }

    fn zone_of(pairs: &[(&str, &str)]) -> Option<Option<GraceZone>> {
        grace_reading(&headers(pairs), NOW_MS).map(|reading| reading.zone)
    }

    #[test]
    fn no_grace_window_without_the_limiter_an_eligible_status_or_any_grace_used() {
        assert_eq!(zone_of(&[("grace-5h-utilization", "0.5")]), None);
        assert_eq!(zone_of(&[("status", "allowed"), ("grace-status", "eligible"), ("grace-5h-utilization", "0.5")]), Some(None));
        assert_eq!(zone_of(&[("status", "allowed"), ("grace-5h-utilization", "0"), ("grace-7d-utilization", "junk")]), Some(None));
    }

    #[test]
    fn the_grace_window_is_picked_by_use_and_reset_order() {
        let five_hour = zone_of(&[
            ("status", "allowed"),
            ("grace-5h-utilization", "0.4"),
            ("grace-7d-utilization", "0.2"),
            ("5h-reset", "1793410000"),
            ("7d-reset", "1793405000"),
        ]);
        assert_eq!(
            five_hour,
            Some(Some(GraceZone { rate_limit_type: "five_hour", resets_at: Some(1_793_410_000.0), extra_usage_status: None, paid_by: "allowance" }))
        );
        let weekly = zone_of(&[
            ("status", "allowed"),
            ("grace-5h-utilization", "0.4"),
            ("grace-7d-utilization", "0.2"),
            ("5h-reset", "1793405000"),
            ("7d-reset", "1793900000"),
        ]);
        assert_eq!(weekly.flatten().map(|zone| (zone.rate_limit_type, zone.resets_at)), Some(("seven_day", Some(1_793_900_000.0))));
        let lapsed = zone_of(&[("status", "allowed"), ("grace-5h-utilization", "2"), ("5h-reset", "1793300000")]);
        assert_eq!(lapsed.flatten().map(|zone| (zone.rate_limit_type, zone.resets_at)), Some(("five_hour", None)));
        let credits = zone_of(&[("status", "rejected"), ("grace-7d-utilization", "1"), ("overage-status", "allowed_warning")]);
        let credits = credits.flatten().unwrap();
        assert_eq!((credits.paid_by, credits.extra_usage_status.as_deref()), ("credits", Some("allowed_warning")));
    }

    #[test]
    fn a_held_window_owes_one_turn_note_unless_overage_covers_it() {
        let entering = headers(&[("status", "allowed"), ("grace-5h-utilization", "0.5"), ("5h-reset", "1793410000")]);
        let mut wrap_up = WrapUp::default();
        wrap_up.apply_response(&entering, NOW_MS);
        assert!(wrap_up.get_zone(NOW_MS).is_some() && wrap_up.subagent_note_due(NOW_MS));
        assert!(wrap_up.take_turn_note(NOW_MS));
        assert!(!wrap_up.take_turn_note(NOW_MS));
        wrap_up.mark_start_note_placed();
        assert_eq!(wrap_up.continue_after_wrap_up_at(NOW_MS), Some((1_793_410_000.0, "five_hour")));
        wrap_up.apply_response(&headers(&[("status", "allowed")]), NOW_MS - 1.0);
        assert!(wrap_up.get_zone(NOW_MS).is_some());
        assert!(wrap_up.get_zone(1_793_410_000_000.0).is_none());

        let covered = headers(&[("status", "allowed"), ("grace-5h-utilization", "0.5"), ("overage-in-use", "true")]);
        let mut wrap_up = WrapUp::default();
        wrap_up.apply_response(&covered, NOW_MS);
        assert!(wrap_up.get_zone(NOW_MS).is_some() && !wrap_up.subagent_note_due(NOW_MS) && !wrap_up.take_turn_note(NOW_MS));
    }

    #[test]
    fn a_window_paid_by_credits_is_only_kept_once_held() {
        let credits = headers(&[("status", "rejected"), ("grace-5h-utilization", "1"), ("overage-status", "allowed")]);
        let mut wrap_up = WrapUp::default();
        wrap_up.apply_response(&credits, NOW_MS);
        assert!(wrap_up.get_zone(NOW_MS).is_none());
        wrap_up.apply_response(&headers(&[("status", "allowed"), ("grace-5h-utilization", "0.9")]), NOW_MS + 1.0);
        wrap_up.apply_response(&credits, NOW_MS + 2.0);
        let zone = wrap_up.get_zone(NOW_MS + 2.0).cloned().unwrap();
        assert_eq!((zone.paid_by, wrap_up.covered), ("credits", true));
        wrap_up.on_refused();
        assert_eq!((wrap_up.zone.as_ref().unwrap().extra_usage_status.as_deref(), wrap_up.covered), (None, false));
        wrap_up.leave(NOW_MS + 3.0);
        wrap_up.apply_response(&credits, NOW_MS + 2.5);
        assert!(wrap_up.zone.is_none());
    }

    #[test]
    fn a_warning_inside_a_grace_window_reads_the_windows_overage_status() {
        let zone = GraceZone { rate_limit_type: "five_hour", resets_at: Some(1_793_414_400.0), extra_usage_status: Some("allowed_warning".into()), paid_by: "allowance" };
        let (event, _) = infos_in(
            &[("status", "allowed"), ("overage-status", "allowed"), ("5h-utilization", "0.95"), ("5h-reset", "1793414400")],
            None,
            Some(&zone),
        );
        assert_eq!(
            event,
            r#"{"status":"allowed_warning","resetsAt":1793414400,"rateLimitType":"five_hour","utilization":0.95,"overageStatus":"allowed_warning","isUsingOverage":false,"rateLimitGraceActive":true,"unifiedWindows":{"five_hour":{"utilization":0.95,"resetsAt":1793414400}}}"#
        );
    }

    #[test]
    fn missing_headers_read_as_allowed() {
        let (event, metadata) = infos(&[], None);
        assert_eq!(event, r#"{"status":"allowed","isUsingOverage":false}"#);
        assert_eq!(metadata, r#"{"status":"allowed","resetsAt":null,"rateLimitType":null,"isUsingOverage":false}"#);
    }

    #[test]
    fn utilization_past_the_time_threshold_warns() {
        let (event, metadata) = infos(
            &[
                ("status", "allowed"),
                ("reset", "1793414400"),
                ("representative-claim", "five_hour"),
                ("fallback", "available"),
                ("5h-utilization", "0.95"),
                ("5h-reset", "1793414400"),
                ("7d-utilization", "0.3"),
                ("7d-reset", "1793900000"),
                ("overage-status", "allowed"),
                ("overage-reset", "1794300000"),
                ("overage-scope", "service"),
                ("upgrade-paths", "a, b"),
            ],
            Some(json!({"hasExtraUsageEnabled": false})),
        );
        assert_eq!(
            event,
            r#"{"status":"allowed_warning","resetsAt":1793414400,"rateLimitType":"five_hour","utilization":0.95,"overageStatus":"allowed","overageResetsAt":1794300000,"isUsingOverage":false,"unifiedWindows":{"five_hour":{"utilization":0.95,"resetsAt":1793414400},"seven_day":{"utilization":0.3,"resetsAt":1793900000}},"overageEnabled":false}"#
        );
        assert_eq!(metadata, r#"{"status":"allowed_warning","resetsAt":1793414400,"rateLimitType":"five_hour","isUsingOverage":false}"#);
    }

    #[test]
    fn rejected_with_overage_uses_overage() {
        let (event, metadata) = infos(
            &[
                ("status", "rejected"),
                ("reset", "1793407200"),
                ("representative-claim", "seven_day"),
                ("overage-status", "allowed_warning"),
                ("overage-reset", "1794200000"),
                ("overage-scope", "channel"),
                ("overage-in-use", "true"),
                ("overage-period-monthly-utilization", "0.4"),
                ("overage-period-channel-utilization", "0.2"),
                ("7d-utilization", "1.0"),
                ("7d-reset", "1793407200"),
                ("7d-surpassed-threshold", "1.0"),
                ("5h-utilization", "0.2"),
                ("5h-reset", "1793403000"),
            ],
            None,
        );
        assert_eq!(
            event,
            r#"{"status":"rejected","resetsAt":1793407200,"rateLimitType":"seven_day","overageStatus":"allowed_warning","overageResetsAt":1794200000,"limitScope":"channel","isUsingOverage":true,"overageInUse":true,"overagePeriodMonthly":{"utilization":0.4},"overagePeriodChannel":{"utilization":0.2},"unifiedWindows":{"five_hour":{"utilization":0.2,"resetsAt":1793403000},"seven_day":{"utilization":1,"resetsAt":1793407200}}}"#
        );
        assert_eq!(metadata, r#"{"status":"rejected","resetsAt":1793407200,"rateLimitType":"seven_day","isUsingOverage":true}"#);
    }

    #[test]
    fn server_threshold_warns_and_disabled_overage_is_retired() {
        let (event, _) = infos(
            &[
                ("status", "allowed"),
                ("reset", "1793403000"),
                ("7d-utilization", "0.8"),
                ("7d-reset", "1793600000"),
                ("7d-surpassed-threshold", "0.75"),
                ("overage-status", "rejected"),
                ("overage-disabled-reason", "org_spend_cap_reached"),
                ("overage-scope", "organization"),
                ("overage-utilization", "0.5"),
                ("overage-reset", "1793500000"),
                ("overage-surpassed-threshold", "0.5"),
            ],
            Some(json!({"hasExtraUsageEnabled": false})),
        );
        assert_eq!(
            event,
            r#"{"status":"allowed_warning","resetsAt":1793600000,"rateLimitType":"seven_day","utilization":0.8,"overageStatus":"rejected","overageResetsAt":1793500000,"overageDisabledReason":"org_level_disabled_until","isUsingOverage":false,"surpassedThreshold":0.75,"unifiedWindows":{"seven_day":{"utilization":0.8,"resetsAt":1793600000}},"overageEnabled":false}"#
        );
    }

    #[test]
    fn a_fast_week_is_not_a_phone_limit_warning() {
        for (used, status) in [("0.25", "allowed"), ("0.50", "allowed"), ("0.75", "allowed_warning")] {
            let (event, metadata) = infos(&[
                ("status", "allowed"), ("7d-utilization", used), ("7d-surpassed-threshold", used),
                ("7d-reset", "1793600000"),
            ], None);
            let event: Value = serde_json::from_str(&event).unwrap();
            assert_eq!(event["status"], status);
            assert_eq!(serde_json::from_str::<Value>(&metadata).unwrap()["status"], status);
            assert_eq!(event.get("fastPace").and_then(Value::as_str), (status == "allowed").then_some("seven_day"));
        }
    }

    #[test]
    fn member_warning_uses_actual_coverage_and_threshold_only_readings() {
        let reading = |threshold, status| parse(&headers(&[
            ("7d-surpassed-threshold", threshold), ("overage-status", status),
        ]), NOW_MS, None).own;
        assert!(!window_warning_due(&reading("0.25", "rejected"), false));
        assert!(!window_warning_due(&reading("0.50", "rejected"), true));
        assert!(!window_warning_due(&reading("0.95", "allowed"), true));
        assert!(window_warning_due(&reading("0.95", "rejected"), true));
        let mut capped = reading("0.95", "rejected");
        capped.overage_status = None;
        capped.overage_disabled_reason = Some("member_zero_credit_limit".into());
        assert!(window_warning_due(&capped, true));
    }

    #[test]
    fn raw_warning_reads_as_allowed() {
        let (event, _) =
            infos(&[("status", "allowed_warning"), ("representative-claim", "seven_day"), ("reset", "1793500000")], None);
        assert_eq!(event, r#"{"status":"allowed","resetsAt":1793500000,"rateLimitType":"seven_day","isUsingOverage":false}"#);
    }

    #[test]
    fn expired_rejection_clears_the_mirror() {
        let (event, metadata) =
            infos(&[("status", "rejected"), ("reset", "1793399900"), ("representative-claim", "five_hour")], None);
        assert_eq!((event.as_str(), metadata.as_str()), ("none", "null"));
    }

    #[test]
    fn a_window_seen_earlier_keeps_warning() {
        let mut store = Store::default();
        let first = headers(&[("status", "allowed"), ("5h-utilization", "0.95"), ("5h-reset", "1793414400")]);
        let parsed = parse(&first, NOW_MS, None);
        store.stale(NOW_MS);
        store.apply_readings(&parsed.readings, &parsed.base, NOW_MS, false);
        let later = NOW_MS + 60_000.0;
        let bare = headers(&[("status", "allowed")]);
        let parsed = parse(&bare, later, None);
        store.stale(later);
        store.apply_readings(&parsed.readings, &parsed.base, later, false);
        let derived = store.derive(&parsed.base, &parsed.readings, later, later);
        assert_eq!(derived.status, "allowed_warning");
        assert_eq!(derived.rate_limit_type.as_deref(), Some("five_hour"));
    }

    #[test]
    fn a_grant_lifts_the_refusal_as_overage() {
        set(Limits {
            status: "rejected".into(),
            overage_status: Some("rejected".into()),
            overage_disabled_reason: Some("member_zero_credit_limit".into()),
            ..Limits::allowed()
        });
        grant_overage();
        let limits = current();
        assert_eq!(limits.status, "allowed");
        assert_eq!(limits.overage_status.as_deref(), Some("allowed"));
        assert!(limits.is_using_overage && limits.overage_disabled_reason.is_none());
    }

    fn near_limit_store(utilization: &str, overage: &str) -> (Store, Limits) {
        let reset = format!("{}", NOW_MS / 1000.0 + 3600.0);
        let answer = headers(&[("status", "allowed"), ("5h-utilization", utilization), ("5h-reset", &reset), ("overage-status", overage)]);
        let parsed = parse(&answer, NOW_MS, None);
        let mut store = Store::default();
        store.apply_readings(&parsed.readings, &parsed.base, NOW_MS, false);
        (store, parsed.base)
    }

    #[test]
    fn the_near_limit_hint_arms_once_per_five_hour_reset() {
        let (mut store, base) = near_limit_store("0.96", "rejected");
        store.note_near_limit(&base, NOW_MS, || NEAR_LIMIT);
        assert!(std::mem::take(&mut store.near_limit_hint));
        store.note_near_limit(&base, NOW_MS, || NEAR_LIMIT);
        assert!(!store.near_limit_hint);
        let (mut store, base) = near_limit_store("0.96", "rejected");
        store.note_near_limit(&base, NOW_MS, || 0.9975);
        assert!(!store.near_limit_hint);
        let (mut store, base) = near_limit_store("0.97", "allowed");
        store.note_near_limit(&base, NOW_MS, || NEAR_LIMIT);
        assert!(!store.near_limit_hint);
        let (mut store, base) = near_limit_store("0.96", "rejected");
        store.note_near_limit(&base, NOW_MS, || NEAR_LIMIT);
        store.note_near_limit(&base, NOW_MS + 4_000_000.0, || NEAR_LIMIT);
        assert_eq!(store.near_limit_key, None);
    }

    #[test]
    fn served_texts_lose_hidden_and_look_alike_characters() {
        assert_eq!(
            served_text_clean("  Wrap\u{200B} up\tnow \u{2039}b\u{203A} \u{300C}x\u{300D} \u{2500} ok ").as_deref(),
            Some("Wrap up now &lt;b&gt; (x) ok")
        );
        assert_eq!(served_text_clean(" \u{200B} "), None);
        assert_eq!(served_text_clean(&"x".repeat(2001)), None);
        assert_eq!(served_text_clean("{a} (b)").as_deref(), Some("{a} (b)"));
    }

    #[test]
    fn a_surpassed_threshold_reads_as_a_whole_percentage() {
        assert_eq!(threshold_percent(Some(0.75)), Some(75));
        assert_eq!(threshold_percent(Some(0.999)), Some(99));
        assert_eq!(threshold_percent(Some(0.0)), None);
        assert_eq!(threshold_percent(Some(1.0)), None);
        assert_eq!(threshold_percent(None), None);
    }

    #[test]
    fn the_latest_placed_note_is_read_back_from_the_conversation() {
        let text = "[quota-state-test wrap up]".to_string();
        PLACED_NOTES.lock().unwrap().push((text.clone(), "wrap_up"));
        let messages = vec![
            crate::api::Message::user("prompt"),
            crate::api::Message::user(text.clone()),
            crate::api::Message::assistant_blocks(vec![crate::api::ContentBlock::text("ok")]),
        ];
        assert_eq!(latest_note(&messages), Some("wrap_up"));
        assert_eq!(latest_note(&messages[..1]), None);
    }

    #[test]
    fn a_pooled_group_budget_line_names_its_reset() {
        let manages = crate::usage_credits::manages_own_credits(crate::usage_credits::plan().as_deref());
        let ahead = (now_ms() / 1000.0).floor() + 7200.0;
        let pooled = Limits {
            status: "rejected".into(),
            overage_status: Some("rejected".into()),
            overage_scope: Some("group_pool".into()),
            overage_resets_at: Some(ahead),
            ..Limits::allowed()
        };
        assert_eq!(
            limit_line(&pooled),
            format!("You've hit your team's pooled group budget \u{b7} resets {}{}", reset_with_zone(Some(ahead)).unwrap(), raise_at(manages))
        );
        let passed = Limits { overage_resets_at: Some(ahead - 86_400.0), ..pooled.clone() };
        assert_eq!(limit_line(&passed), format!("You've hit your team's pooled group budget{}", raise_at(manages)));
        let windowed = Limits { rate_limit_type: Some("seven_day_overage_included".into()), resets_at: Some(ahead), ..pooled };
        assert_eq!(
            limit_line(&windowed),
            format!("You've hit your team's pooled group budget{} \u{b7} your Fable limit resets {}", raise_at(manages), reset_with_zone(Some(ahead)).unwrap())
        );
    }

    fn continuation(non_interactive: bool) -> Continuation {
        Continuation {
            non_interactive,
            manages: true,
            hosted: false,
            credits_command: true,
            desktop_agent: false,
            slash_off: false,
            held: false,
            organization: false,
            cap_url: PERSONAL_URL,
            picker: Some(if non_interactive { "--model" } else { "/model" }),
        }
    }

    #[test]
    fn the_fable_limit_says_how_to_go_on() {
        let fable = Limits { status: "rejected".into(), rate_limit_type: Some("seven_day_overage_included".into()), ..Limits::default() };
        let line = "You've hit your Fable limit \u{b7} resets 9pm (UTC)";
        let headless = continuation(true);
        assert_eq!(
            fable_limit_continuation(&fable, line, None, false, &headless),
            format!(". Switch to another model, or manage usage credits at {PERSONAL_URL}, to continue.")
        );
        let hosted = Continuation { hosted: true, ..headless };
        assert_eq!(fable_limit_continuation(&fable, line, None, false, &hosted), ". Switch to another model to continue.");
        let no_overage = ["upgrade".to_string()];
        assert_eq!(fable_limit_continuation(&fable, line, Some(&no_overage), false, &headless), ". Switch to another model to continue.");
        assert_eq!(fable_limit_continuation(&fable, line, None, true, &headless), "");
        let weekly = Limits { rate_limit_type: Some("seven_day".into()), ..fable.clone() };
        assert_eq!(fable_limit_continuation(&weekly, line, None, false, &headless), "");
        assert_eq!(fable_limit_continuation(&fable, "This service is disabled for your org", None, false, &headless), "");
        let terminal = continuation(false);
        assert_eq!(fable_limit_continuation(&fable, line, None, false, &terminal), "");
        let held = Continuation { held: true, ..terminal };
        assert_eq!(fable_limit_continuation(&fable, line, None, false, &held), ". Run /usage-credits to continue or switch models with /model.");
        assert_eq!(fable_limit_continuation(&fable, line, None, false, &Continuation { manages: false, ..held }), ". /model to switch models.");
    }

    #[test]
    fn credit_refusals_give_no_web_address_in_a_hosted_session() {
        let headless = continuation(true);
        let hosted = Continuation { hosted: true, ..headless };
        assert_eq!(
            credits_model_refusal(Some("out_of_credits"), "Fable", None, &headless),
            format!("You're out of usage credits. Switch to another model, or manage usage credits at {PERSONAL_URL}, to continue.")
        );
        assert_eq!(credits_model_refusal(Some("out_of_credits"), "Fable", None, &hosted), "You're out of usage credits. Switch to another model to continue.");
        assert_eq!(credits_model_refusal(Some("org_level_disabled"), "Fable", None, &hosted), "Fable requires usage credits. Switch to another model to continue.");
        let channel = Limits { overage_scope: Some("channel".into()), ..Limits::default() };
        assert_eq!(
            credits_model_refusal(Some("org_spend_cap_reached"), "Fable", Some(&channel), &continuation(false)),
            "You've hit your channel's monthly spend limit. Run /usage-credits to manage your limit and keep using Fable or switch models to continue this chat."
        );
        assert_eq!(
            credits_model_refusal(None, "Fable", None, &Continuation { hosted: true, ..continuation(false) }),
            "Fable requires usage credits. /model to switch models."
        );

        let off = Continuation { credits_command: false, ..headless };
        assert_eq!(
            long_context_refusal(&off),
            format!("API Error: Usage credits required for 1M context \u{b7} turn on usage credits at {PERSONAL_URL} (they take effect in a new session), or use --model to switch to standard context")
        );
        assert_eq!(
            long_context_refusal(&Continuation { hosted: true, ..off }),
            "API Error: Usage credits required for 1M context \u{b7} see Usage in Settings (they take effect in a new session), or use --model to switch to standard context"
        );
        assert_eq!(
            long_context_refusal(&Continuation { hosted: true, cap_url: ADMIN_URL, picker: None, ..off }),
            "API Error: Usage credits required for 1M context \u{b7} an admin can turn on usage credits in admin settings on the web (they take effect in a new session)"
        );
        assert_eq!(
            long_context_refusal(&continuation(false)),
            "API Error: Usage credits required for 1M context \u{b7} run /usage-credits to turn them on (they take effect after you restart Claude Code), or /model to switch to standard context"
        );
    }

    #[test]
    fn a_limit_refusal_names_its_state_and_its_bare_plan_line() {
        let at = (now_ms() / 1000.0).floor() + 3.0 * 86_400.0;
        let at_text = at.to_string();
        let weekly = refusal_fields(&headers(&[("representative-claim", "seven_day"), ("reset", &at_text), ("overage-status", "rejected")]));
        let bare = format!("You've hit your weekly limit \u{b7} resets {}", reset_with_zone(Some(at)).unwrap());
        let extra = crate::rate_limits::Extra::default();
        let params = usage_limit_params(&weekly, &extra, &bare, &bare).unwrap();
        assert_eq!(
            params,
            json!({
                "rate_limit_info": {"status": "rejected", "resetsAt": at as i64, "rateLimitType": "seven_day", "overageStatus": "rejected", "isUsingOverage": false},
                "plan_limit_line": bare.clone(),
            })
        );
        let advised = format!("{bare}. Switch to another model to continue.");
        assert!(usage_limit_params(&weekly, &extra, &bare, &advised).unwrap().get("plan_limit_line").is_none());
        assert_eq!(usage_limit_params(&weekly, &extra, "This service is disabled for your org", "This service is disabled for your org"), None);
        let paused = crate::rate_limits::Extra { daily_cap_paused: true, member_spend_period: Some(Some("weekly".into())), ..Default::default() };
        let pause = refusal_fields(&headers(&[("overage-disabled-reason", "org_spend_cap_reached")]));
        let info = &usage_limit_params(&pause, &paused, crate::usage_limits::admin_request::PAUSED, crate::usage_limits::admin_request::PAUSED).unwrap()["rate_limit_info"];
        assert_eq!(
            info,
            &json!({"status": "rejected", "overageDisabledReason": "org_level_disabled_until", "memberSpendLimit": {"period": "weekly"}, "isUsingOverage": false, "dailyCapPaused": true})
        );
    }

    #[test]
    fn a_credits_only_model_refusal_carries_the_body_credit_details() {
        let body = json!({"error": {"details": {"error_code": "credits_required", "disabled_reason": "out_of_credits", "can_user_purchase_credits": true, "has_chargeable_saved_payment_method": false}}});
        assert_eq!(
            credits_refusal_params(None, &body),
            json!({"rate_limit_info": {"status": "rejected", "overageDisabledReason": "out_of_credits", "isUsingOverage": false, "errorCode": "credits_required", "canUserPurchaseCredits": true, "hasChargeableSavedPaymentMethod": false}})
        );
        let named = refusal_fields(&headers(&[("representative-claim", "overage"), ("overage-disabled-reason", "org_level_disabled_until"), ("overage-scope", "group_pool")]));
        let extra = crate::rate_limits::Extra::default();
        assert_eq!(
            credits_refusal_params(Some((&named, &extra)), &body),
            json!({"rate_limit_info": {
                "status": "rejected", "rateLimitType": "overage", "overageDisabledReason": "org_level_disabled_until", "limitScope": "group_pool",
                "isUsingOverage": false, "errorCode": "credits_required", "canUserPurchaseCredits": true, "hasChargeableSavedPaymentMethod": false,
            }})
        );
    }

    #[test]
    fn the_long_context_clamp_holds_every_larger_window_to_200k() {
        assert!(!long_context_clamped());
        assert_eq!(credits_held_window(1_000_000), 1_000_000);
        assert!(clamp_long_context());
        assert!(!clamp_long_context(), "the latch trips once");
        assert_eq!(credits_held_window(1_000_000), STANDARD_WINDOW);
        assert_eq!(credits_held_window(150_000), 150_000);
        assert_eq!(crate::config::context_window("claude-3-haiku"), 200_000);
        assert!(crate::config::context_window("claude-opus-4-6[1m]") <= STANDARD_WINDOW);
    }
}
