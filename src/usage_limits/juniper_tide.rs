use std::sync::Mutex;

use serde_json::{json, Value};

use super::reset_grants::Asker;
use super::{fill_date, line, read_usage, reset_rate_limits, rollout, rollout_version, within, UsageOutcome, UsageRead};
use crate::quota_state::Limits;

const GATE: &str = "tengu_nifty_lemur";
const PROGRAM: &str = "juniper_tide";
const CLAIM_TIMEOUT_MS: u64 = 25_000;
const CLAIM_DEADLINE_MS: u64 = 35_000;
const MAX_FAILURES: u32 = 3;
const ASK_TIMEOUT_MS: u64 = 12_000;

pub const NOT_AVAILABLE: &str = "A 5-hour limit reset isn't available right now.";
const BEING_RESET: &str = "Your 5-hour limit is already being reset \u{b7} one moment";
const BAD_LOGIN: &str = "Couldn't reset your 5-hour limit with this login \u{b7} run /login, then try again";
pub const CLAIMING_MESSAGE: &str = "Resetting your 5-hour limit\u{2026}";

pub struct TideCopy {
    pub label: String,
    pub notice_line: String,
    pub spent_line: String,
    pub success_line: String,
    pub unavailable_line: String,
}

pub fn copy() -> TideCopy {
    let c = rollout(GATE);
    TideCopy {
        label: line(&c, "label", "Reset your 5-hour limit now"),
        notice_line: line(&c, "noticeLine", "/limit-reset to reset your 5-hour limit now \u{b7} uses weekly limit \u{b7} 1/week"),
        spent_line: line(&c, "spentLine", "Weekly reset used \u{b7} available again {date}"),
        success_line: line(&c, "successLine", "5-hour limit reset \u{b7} next reset available {date} \u{b7} your weekly limit still applies"),
        unavailable_line: line(&c, "unavailableLine", "Couldn't reset your 5-hour limit right now \u{b7} try again in a moment"),
    }
}

pub fn enabled() -> bool {
    rollout(GATE).get("enabled") == Some(&Value::Bool(true))
}

pub fn config_version() -> f64 {
    rollout_version(&rollout(GATE))
}

fn auto_continue() -> bool {
    rollout(GATE).get("autoContinue") != Some(&Value::Bool(false))
}

#[derive(Clone, Debug, PartialEq)]
pub struct Status {
    pub eligible: bool,
    pub ineligible_reason: Option<String>,
    pub in_experiment: bool,
    pub arm: Option<String>,
    pub available: bool,
    pub next_available_at: Option<String>,
}

pub fn parse(block: Option<&Value>) -> Option<Status> {
    let block = block.filter(|v| !v.is_null())?;
    let Some(eligible) = block.get("eligible").and_then(Value::as_bool) else {
        super::debug("[juniper-tide] ignoring a malformed status block: eligible is required");
        return None;
    };
    let reasons = [
        "tier", "tenure", "surface", "mobile", "cli_version", "not_at_wall", "weekly_limit", "no_weekly_limit", "other_experiment", "extra_usage", "unavailable", "unknown",
    ];
    Some(Status {
        eligible,
        ineligible_reason: match block.get("ineligible_reason") {
            None | Some(Value::Null) => None,
            other => Some(super::one_of(other, &reasons, "unknown")),
        },
        in_experiment: block.get("in_experiment").and_then(Value::as_bool).unwrap_or(false),
        arm: block.get("arm").and_then(Value::as_str).filter(|a| matches!(*a, "control" | "reset")).map(str::to_string),
        available: block.get("available").and_then(Value::as_bool).unwrap_or(false),
        next_available_at: block.get("next_available_at").and_then(Value::as_str).map(str::to_string),
    })
}

#[derive(Clone, Debug)]
enum Phase {
    Idle,
    Asking { resets_at: f64, epoch: String },
    Answered { resets_at: f64, epoch: String, status: Option<Status> },
    Failed { resets_at: f64, epoch: String, failures: u32 },
}

struct State {
    phase: Phase,
    shown_wall: Option<f64>,
    claiming: bool,
    continuable_wall: Option<f64>,
    unsettled_wall: Option<f64>,
}

static STATE: Mutex<State> = Mutex::new(State { phase: Phase::Idle, shown_wall: None, claiming: false, continuable_wall: None, unsettled_wall: None });

fn with<T>(f: impl FnOnce(&mut State) -> T) -> T {
    f(&mut STATE.lock().unwrap_or_else(|e| e.into_inner()))
}

fn five_hour_wall(limits: &Limits) -> bool {
    limits.blocks_until_reset() && limits.rate_limit_type.as_deref() == Some("five_hour") && super::wall_capable()
}

fn answered(limits: &Limits) -> Option<Option<Status>> {
    let epoch = super::account_epoch();
    match with(|s| s.phase.clone()) {
        Phase::Answered { resets_at, epoch: e, status } if Some(resets_at) == limits.resets_at && e == epoch => Some(status),
        _ => None,
    }
}

fn failed(limits: &Limits) -> bool {
    let epoch = super::account_epoch();
    matches!(with(|s| s.phase.clone()), Phase::Failed { resets_at, epoch: e, .. } if Some(resets_at) == limits.resets_at && e == epoch)
}

fn date(at: Option<&str>) -> Option<String> {
    super::parse_ms(at).and_then(|ms| super::when((ms / 1000.0).floor(), false, true, true))
}

pub fn offered(limits: &Limits, now_ms: f64) -> bool {
    matches!(answered(limits), Some(Some(status)) if status.arm.as_deref() == Some("reset") && status.available)
        && five_hour_wall(limits)
        && limits.resets_at.is_some_and(|at| at * 1000.0 > now_ms)
        && !super::low_priority::active()
        && enabled()
}

pub fn spent_line(limits: &Limits, now_ms: f64) -> Option<String> {
    let Some(Some(status)) = answered(limits) else { return None };
    if !five_hour_wall(limits)
        || status.arm.as_deref() != Some("reset")
        || status.available
        || status.next_available_at.is_none()
        || limits.resets_at.map_or(true, |at| at * 1000.0 <= now_ms)
        || !enabled()
    {
        return None;
    }
    Some(fill_date(&copy().spent_line, date(status.next_available_at.as_deref()).as_deref()))
}

pub async fn ask(limits: &Limits, asker: Asker) {
    if !enabled() || !five_hour_wall(limits) {
        return;
    }
    let Some(resets_at) = limits.resets_at else { return };
    let epoch = super::account_epoch();
    let mut failures = 0;
    match with(|s| s.phase.clone()) {
        Phase::Answered { resets_at: r, epoch: e, .. } | Phase::Asking { resets_at: r, epoch: e } if r == resets_at && e == epoch => return,
        Phase::Failed { resets_at: r, epoch: e, failures: f } if r == resets_at && e == epoch => {
            if asker == Asker::Wall && f >= MAX_FAILURES {
                return;
            }
            failures = f;
        }
        _ => {}
    }
    with(|s| s.phase = Phase::Asking { resets_at, epoch: epoch.clone() });
    let outcome = within(ASK_TIMEOUT_MS, read_usage(&UsageRead::AtWall { surface: "cli_menu".into() }, "juniper-tide")).await.unwrap_or(UsageOutcome::Failed);
    with(|s| {
        if !matches!(&s.phase, Phase::Asking { resets_at: r, epoch: e } if *r == resets_at && *e == epoch) {
            return;
        }
        s.phase = match outcome {
            UsageOutcome::Failed | UsageOutcome::NoProfileScope => {
                if matches!(outcome, UsageOutcome::NoProfileScope) {
                    Phase::Answered { resets_at, epoch, status: None }
                } else {
                    Phase::Failed { resets_at, epoch, failures: failures + 1 }
                }
            }
            UsageOutcome::NotAuthorized => Phase::Answered { resets_at, epoch, status: None },
            UsageOutcome::Answered(body) => Phase::Answered { resets_at, epoch, status: parse(body.get(PROGRAM)) },
        };
    });
}

pub async fn ask_at_wall(limits: &Limits) {
    if !enabled() || !five_hour_wall(limits) {
        return;
    }
    with(|s| s.continuable_wall = limits.resets_at);
    ask(limits, Asker::Wall).await;
}

pub fn note_shown(limits: &Limits) -> bool {
    let Some(at) = limits.resets_at else { return false };
    with(|s| {
        if s.shown_wall == Some(at) {
            return false;
        }
        s.shown_wall = Some(at);
        true
    })
}

pub async fn retry(limits: &Limits) {
    if failed(limits) {
        ask(limits, Asker::Dialog).await;
    }
}

pub type Outcome = super::reset_grants::Outcome;

fn answer(outcome: &'static str, text: impl Into<String>) -> Outcome {
    Outcome { outcome, text: text.into() }
}

async fn claim() -> (String, Option<String>) {
    if super::organization_uuid().is_none() {
        super::debug("[juniper-tide] no OAuth organization; cannot claim");
        return ("auth_error".into(), None);
    }
    let answer = match reset_rate_limits(json!({ "program": PROGRAM }), CLAIM_TIMEOUT_MS).await {
        Ok(answer) => answer,
        Err(super::CallError::NoAuth(detail)) => {
            super::warn(&format!("[juniper-tide] claim not sent: {detail}"));
            return ("auth_error".into(), None);
        }
        Err(super::CallError::Failed) => return ("error".into(), None),
    };
    match answer.status {
        429 => return ("rate_limited".into(), None),
        401 | 403 => return ("auth_error".into(), None),
        s if !(200..300).contains(&s) => return ("error".into(), None),
        _ => {}
    }
    let Some(body) = answer.body.filter(Value::is_object) else {
        crate::error_ring::remember_message("[juniper-tide] unreadable claim response");
        super::warn("[juniper-tide] unreadable claim response");
        return ("error".into(), None);
    };
    let results = ["reset", "already_used", "not_limited", "ineligible", "unavailable"];
    (super::one_of(body.get("result"), &results, "unavailable"), body.get("next_available_at").and_then(Value::as_str).map(str::to_string))
}

pub async fn use_reset(asker: Asker) -> Outcome {
    let copy = copy();
    let limits = crate::quota_state::current();
    if answered(&limits).is_none() {
        let pending = matches!(with(|s| s.phase.clone()), Phase::Asking { .. });
        ask(&limits, asker).await;
        if pending && failed(&crate::quota_state::current()) {
            ask(&crate::quota_state::current(), asker).await;
        }
    }
    let limits = crate::quota_state::current();
    let now = super::now_ms();
    let Some(resets_at) = limits.resets_at.filter(|_| offered(&limits, now)) else {
        if let Some(spent) = spent_line(&limits, now) {
            return answer("spent", spent);
        }
        return if failed(&limits) { answer("unavailable", copy.unavailable_line) } else { answer("not_offered", NOT_AVAILABLE) };
    };
    if with(|s| std::mem::replace(&mut s.claiming, true)) {
        return answer("unavailable", BEING_RESET);
    }
    let (result, next) = within(CLAIM_DEADLINE_MS, claim()).await.unwrap_or_else(|| ("error".into(), None));
    with(|s| s.claiming = false);
    match result.as_str() {
        "reset" | "not_limited" => {
            let continues = with(|s| {
                s.unsettled_wall = None;
                let yes = auto_continue() && s.continuable_wall == Some(resets_at);
                s.continuable_wall = None;
                yes
            });
            after_reset(resets_at, continues);
            let date = if result == "reset" { date(next.as_deref()) } else { None };
            let text = fill_date(&copy.success_line, date.as_deref());
            answer("reset", if continues { text } else { format!("{text} \u{b7} send a message to continue") })
        }
        "already_used" => {
            with(|s| {
                if let Phase::Answered { resets_at: r, status: Some(status), .. } = &mut s.phase {
                    if *r == resets_at {
                        status.available = false;
                        if next.is_some() {
                            status.next_available_at = next.clone();
                        }
                    }
                }
            });
            let settled = with(|s| {
                let yes = s.unsettled_wall == Some(resets_at);
                if yes {
                    s.unsettled_wall = None;
                }
                yes
            });
            if settled {
                recheck_limits();
            }
            answer("spent", fill_date(&copy.spent_line, date(next.as_deref()).as_deref()))
        }
        "ineligible" => {
            with(|s| {
                if let Phase::Answered { resets_at: r, status: Some(status), .. } = &mut s.phase {
                    if *r == resets_at {
                        status.eligible = false;
                        status.available = false;
                    }
                }
            });
            answer("not_offered", NOT_AVAILABLE)
        }
        "auth_error" => answer("unavailable", BAD_LOGIN),
        _ => {
            if result == "error" {
                with(|s| s.unsettled_wall = Some(resets_at));
            }
            answer("unavailable", copy.unavailable_line)
        }
    }
}

fn recheck_limits() {
    crate::auto_resume::request_recheck();
}

fn after_reset(resets_at: f64, continues: bool) {
    crate::auto_resume::cancel(crate::auto_resume::Cancel::JuniperTide);
    super::low_priority::end(super::low_priority::End::Reset, super::now_ms());
    let mut limits = crate::quota_state::current();
    if limits.status == "rejected" && limits.rate_limit_type.as_deref() == Some("five_hour") && limits.resets_at == Some(resets_at) {
        limits.status = "allowed".into();
        limits.rate_limit_type = None;
        limits.resets_at = None;
        crate::quota_state::set(limits);
    }
    with(|s| {
        if matches!(&s.phase, Phase::Answered { resets_at: r, .. } | Phase::Asking { resets_at: r, .. } | Phase::Failed { resets_at: r, .. } if *r == resets_at) {
            s.phase = Phase::Idle;
        }
    });
    if continues {
        crate::auto_resume::queue_auto_continue();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_keeps_known_arms() {
        let status = parse(Some(&json!({"eligible": true, "arm": "reset", "available": true}))).unwrap();
        assert_eq!(status.arm.as_deref(), Some("reset"));
        assert!(parse(Some(&json!({"arm": "reset"}))).is_none());
        assert_eq!(parse(Some(&json!({"eligible": true, "arm": "other"}))).unwrap().arm, None);
    }
}
