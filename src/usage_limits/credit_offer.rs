use std::sync::Mutex;

use serde_json::Value;

use super::{limit_ui::served, one_of, rollout, rollout_version, line, read_usage, token_id, within, UsageOutcome, UsageRead, SEP};
use crate::quota_state::Limits;

const GATE: &str = "tengu_starry_waterfall";
const BLOCK: &str = "starry_waterfall";
const MAX_FAILURES: u32 = 3;
const ASK_TIMEOUT_MS: u64 = 12_000;
const ANSWER_TTL_MS: f64 = 600_000.0;
const CREDITS_REQUIRED_KEY: &str = "credits_required";

const REASONS: [&str; 14] = [
    "org_not_eligible", "no_program_running", "holdout", "mobile", "surface", "cli_version", "app_version", "auto_reload",
    "auto_reload_unknown", "segment_unknown", "not_assigned", "arm_unknown", "unavailable", "unknown",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    PctOff,
    ExtraCredit,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Status {
    pub eligible: bool,
    pub ineligible_reason: Option<String>,
    pub active: bool,
    pub arm_id: Option<String>,
    pub kind: Option<Kind>,
    pub headline_pct: i64,
    pub menu: Option<String>,
    pub default_bundle_id: Option<String>,
    pub segment: Option<String>,
    pub first_offered_at: Option<String>,
    pub expires_at: Option<String>,
    pub days_left: Option<i64>,
    pub redeemed: bool,
}

fn opt_enum(value: Option<&Value>, values: &[&str]) -> Option<String> {
    match value {
        None | Some(Value::Null) => None,
        other => Some(one_of(other, values, "unknown")),
    }
}

fn opt_id(value: Option<&Value>) -> Option<String> {
    value.and_then(Value::as_str).filter(|id| token_id(id)).map(str::to_string)
}

pub fn parse(block: Option<&Value>) -> Option<Status> {
    let block = block.filter(|v| !v.is_null())?;
    let Some(eligible) = block.get("eligible").and_then(Value::as_bool) else {
        super::debug("[usage-credit-offer] ignoring a malformed status block: eligible is required");
        return None;
    };
    let kind = match block.get("kind").and_then(Value::as_str) {
        Some("pct_off") => Some(Kind::PctOff),
        Some("extra_credit") => Some(Kind::ExtraCredit),
        _ => None,
    };
    let headline = block
        .get("headline_pct")
        .and_then(Value::as_f64)
        .filter(|n| n.fract() == 0.0 && (0.0..=300.0).contains(n))
        .map_or(0, |n| n as i64);
    let days_left = block.get("days_left").and_then(Value::as_f64).filter(|n| n.fract() == 0.0 && *n >= 0.0).map(|n| n as i64);
    let active = block.get("active").and_then(Value::as_bool).unwrap_or(false);
    Some(Status {
        eligible,
        ineligible_reason: opt_enum(block.get("ineligible_reason"), &REASONS),
        active: active && kind.is_some(),
        arm_id: opt_id(block.get("arm_id")),
        kind,
        headline_pct: headline,
        menu: opt_enum(block.get("menu"), &["base", "plus40", "unknown"]),
        default_bundle_id: opt_id(block.get("default_bundle_id")),
        segment: opt_enum(block.get("segment"), &["never", "lapsed", "recent", "unknown"]),
        first_offered_at: block.get("first_offered_at").and_then(Value::as_str).map(str::to_string),
        expires_at: block.get("expires_at").and_then(Value::as_str).map(str::to_string),
        days_left,
        redeemed: block.get("redeemed").and_then(Value::as_bool).unwrap_or(false),
    })
}

pub fn live(status: &Status) -> bool {
    status.active && !status.redeemed && status.kind.is_some() && status.headline_pct > 0 && status.days_left.is_some_and(|d| d > 0)
}

pub fn enabled() -> bool {
    rollout(GATE).get("enabled") == Some(&Value::Bool(true))
        && !super::essential_traffic()
        && crate::policy_limits::allowed("allow_promo_offers")
}

pub struct OfferCopy {
    pub menu_suffix_pct_off: String,
    pub menu_suffix_extra_credit: String,
    pub hint_pct_off: String,
    pub hint_extra_credit: String,
    pub dialog_header_pct_off: String,
    pub dialog_header_extra_credit: String,
    pub banner_pill_pct_off: String,
    pub banner_pill_extra_credit: String,
}

pub fn copy() -> OfferCopy {
    let config = rollout(GATE);
    OfferCopy {
        menu_suffix_pct_off: line(&config, "menuSuffixPctOff", "at least {pct}% off \u{b7} {days} left"),
        menu_suffix_extra_credit: line(&config, "menuSuffixExtraCredit", "get at least {pct}% extra credit \u{b7} {days} left"),
        hint_pct_off: line(&config, "hintPctOff", "Usage credits are at least {pct}% off \u{b7} {days} left \u{b7} /usage-credits"),
        hint_extra_credit: line(&config, "hintExtraCredit", "Buy usage credits and get at least {pct}% extra \u{b7} {days} left \u{b7} /usage-credits"),
        dialog_header_pct_off: line(&config, "dialogHeaderPctOff", "Limited-time offer: at least {pct}% off \u{b7} {days} left"),
        dialog_header_extra_credit: line(&config, "dialogHeaderExtraCredit", "Limited-time offer: at least {pct}% extra credit \u{b7} {days} left"),
        banner_pill_pct_off: line(&config, "bannerPillPctOff", "At least {pct}% off usage credits \u{b7} {days} left"),
        banner_pill_extra_credit: line(&config, "bannerPillExtraCredit", "At least {pct}% extra usage credits \u{b7} {days} left"),
    }
}

pub fn render(template: &str, pct: i64, days_left: Option<i64>) -> Option<String> {
    let mut text = template.to_string();
    match days_left.filter(|d| *d > 0) {
        None => {
            let kept: Vec<&str> = text.split(SEP).filter(|part| !part.contains("{days}")).collect();
            if !kept.is_empty() {
                text = kept.join(SEP);
            }
            text = text.replace("{days}", "").trim().to_string();
        }
        Some(days) => {
            let days = if days == 1 { "1 day".to_string() } else { format!("{days} days") };
            text = text.replace("{days}", &days);
        }
    }
    served(Some(&Value::String(text.replace("{pct}", &pct.to_string()))))
}

#[derive(Clone, Debug)]
enum Phase {
    Idle,
    Asking { key: String, epoch: String, standing: Option<Option<Status>> },
    Answered { key: String, epoch: String, status: Option<Status>, answered_at: f64 },
    Failed { key: String, epoch: String, failures: u32 },
}

static STATE: Mutex<Phase> = Mutex::new(Phase::Idle);

fn state() -> Phase {
    STATE.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

fn set(phase: Phase) {
    *STATE.lock().unwrap_or_else(|e| e.into_inner()) = phase;
}

fn standing() -> Option<Status> {
    let epoch = super::account_epoch();
    match state() {
        Phase::Answered { epoch: e, status, .. } if e == epoch => status,
        Phase::Asking { epoch: e, standing, .. } if e == epoch => standing.flatten(),
        _ => None,
    }
}

pub fn current() -> Option<Status> {
    standing().filter(|status| live(status) && enabled())
}

fn pick(status: &Status, pct_off: &str, extra: &str) -> Option<String> {
    let template = if status.kind == Some(Kind::PctOff) { pct_off } else { extra };
    render(template, status.headline_pct, status.days_left)
}

pub fn menu_suffix() -> Option<String> {
    let status = current()?;
    let copy = copy();
    pick(&status, &copy.menu_suffix_pct_off, &copy.menu_suffix_extra_credit)
}

pub fn hint() -> Option<String> {
    let status = current()?;
    let copy = copy();
    pick(&status, &copy.hint_pct_off, &copy.hint_extra_credit)
}

pub fn banner_pill() -> Option<String> {
    let status = current()?;
    let copy = copy();
    pick(&status, &copy.banner_pill_pct_off, &copy.banner_pill_extra_credit)
}

pub fn dialog_header() -> Option<String> {
    let status = current()?;
    let copy = copy();
    pick(&status, &copy.dialog_header_pct_off, &copy.dialog_header_extra_credit)
}

pub fn wall_key(limits: &Limits) -> Option<String> {
    (limits.blocks_until_reset() && limits.rate_limit_type.is_some()).then(|| {
        format!(
            "{}:{}",
            limits.rate_limit_type.as_deref().unwrap_or_default(),
            limits.resets_at.map_or_else(|| "undefined".to_string(), |at| crate::quota_state::js_value(at).to_string())
        )
    })
}

pub async fn ask(key: &str, surface: &str) {
    let epoch = super::account_epoch();
    let now = super::now_ms();
    let mut failures = 0;
    match state() {
        Phase::Answered { key: k, epoch: e, answered_at, .. } if k == key && e == epoch => {
            if now - answered_at < ANSWER_TTL_MS {
                return;
            }
        }
        Phase::Asking { key: k, epoch: e, .. } if k == key && e == epoch => return,
        Phase::Asking { epoch: e, .. } if e == epoch => return,
        Phase::Failed { key: k, epoch: e, failures: f } if k == key && e == epoch => {
            if f >= MAX_FAILURES {
                return;
            }
            failures = f;
        }
        _ => {}
    }
    let previous = standing();
    set(Phase::Asking { key: key.to_string(), epoch: epoch.clone(), standing: Some(previous) });
    let read = UsageRead::StarryWaterfall { surface: surface.to_string() };
    let outcome = within(ASK_TIMEOUT_MS, read_usage(&read, "usage-credit-offer")).await.unwrap_or(UsageOutcome::Failed);
    settle(key, &epoch, failures, outcome);
}

fn settle(key: &str, epoch: &str, failures: u32, outcome: UsageOutcome) {
    let Phase::Asking { key: k, epoch: e, standing } = state() else { return };
    if k != key || e != epoch {
        return;
    }
    let now = super::now_ms();
    match outcome {
        UsageOutcome::Failed => match standing.flatten() {
            Some(status) => set(Phase::Answered { key: k, epoch: e, status: Some(status), answered_at: now }),
            None => set(Phase::Failed { key: k, epoch: e, failures: failures + 1 }),
        },
        UsageOutcome::Answered(body) => {
            set(Phase::Answered { key: k, epoch: e, status: parse(body.get(BLOCK)), answered_at: now })
        }
        UsageOutcome::NotAuthorized | UsageOutcome::NoProfileScope => {
            set(Phase::Answered { key: k, epoch: e, status: None, answered_at: now })
        }
    }
}

pub async fn ask_at_wall(limits: &Limits, surface: Option<&str>) {
    let Some(key) = wall_key(limits) else { return };
    if enabled() && super::wall_capable() {
        ask(&key, surface.unwrap_or("cli_menu")).await;
    }
}

pub async fn ask_credits_required() {
    if enabled() && super::wall_capable() {
        ask(CREDITS_REQUIRED_KEY, "cli_credits_required").await;
    }
}

pub async fn retry_at_wall(limits: &Limits, surface: Option<&str>) -> bool {
    let Some(key) = wall_key(limits) else { return false };
    if !enabled() || !super::wall_capable() {
        return false;
    }
    let epoch = super::account_epoch();
    match state() {
        Phase::Failed { key: k, epoch: e, failures } if k == key && e == epoch && failures < MAX_FAILURES => {
            ask(&key, surface.unwrap_or("cli_menu")).await;
            true
        }
        _ => false,
    }
}

pub fn used(used_offer: bool) {
    let mark = |status: Status| if used_offer && status.active { Status { active: false, redeemed: true, ..status } } else { status };
    match state() {
        Phase::Answered { key, epoch, status: Some(status), .. } => {
            set(Phase::Answered { key, epoch, status: Some(mark(status)), answered_at: 0.0 })
        }
        Phase::Asking { key, epoch, standing: Some(Some(status)) } => {
            set(Phase::Asking { key, epoch, standing: Some(Some(mark(status))) })
        }
        _ => {}
    }
}

pub fn config_version() -> f64 {
    rollout_version(&rollout(GATE))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn render_drops_days_when_unknown() {
        assert_eq!(render("at least {pct}% off \u{b7} {days} left", 20, None).as_deref(), Some("at least 20% off"));
        assert_eq!(render("at least {pct}% off \u{b7} {days} left", 20, Some(1)).as_deref(), Some("at least 20% off \u{b7} 1 day left"));
    }

    #[test]
    fn parse_requires_kind_for_active() {
        let status = parse(Some(&json!({"eligible": true, "active": true, "headline_pct": 30, "days_left": 3}))).unwrap();
        assert!(!status.active);
        let status = parse(Some(&json!({"eligible": true, "active": true, "kind": "pct_off", "headline_pct": 30, "days_left": 3}))).unwrap();
        assert!(live(&status));
    }
}
