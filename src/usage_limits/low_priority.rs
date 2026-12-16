use std::sync::Mutex;

use reqwest::header::HeaderMap;
use serde_json::Value;

use super::{line, rollout, rollout_version};
use crate::quota_state::Limits;

const GATE: &str = "tengu_toasty_breeze";
pub const COMMAND: &str = "low-priority";
pub const REQUEST_HEADER: (&str, &str) = ("anthropic-usage-limit", "slow");
const BUDGET_RESET: &str = "anthropic-ratelimit-unified-slow-budget-reset";
const FIVE_HOUR_RESET: &str = "anthropic-ratelimit-unified-5h-reset";
const WEEKLY_RESET: &str = "anthropic-ratelimit-unified-7d-reset";
const OVERAGE_IN_USE: &str = "anthropic-ratelimit-unified-overage-in-use";
const COOLOFF_MINUTES: f64 = 10.0;
const COOLOFF_MAX_MINUTES: f64 = 1440.0;
const RETRY_AFTER_MS: f64 = 20_000.0;
const RETRY_MIN_MS: f64 = 5_000.0;
const RETRY_MAX_MS: f64 = 600_000.0;
const MAX_WAIT_MS: f64 = 1_200_000.0;
const MAX_WAIT_MIN_MS: f64 = 60_000.0;
const MAX_WAIT_MAX_MS: f64 = 21_600_000.0;
const JITTER: f64 = 0.3;
const LATE_MS: f64 = 120_000.0;
const RESET_SLACK_S: f64 = 60.0;
const RESET_GRACE_MS: f64 = 60_000.0;
const BUDGET_MEMORY_S: f64 = 691_200.0;

pub struct LowPriorityCopy {
    pub label: String,
    pub notice_line: String,
    pub status_line: String,
    pub allowance_note: String,
    pub wait_banner: String,
    pub budget_exhausted: String,
}

pub fn copy() -> LowPriorityCopy {
    let config = rollout(GATE);
    LowPriorityCopy {
        label: line(&config, "label", "Continue now at lower priority"),
        notice_line: line(&config, "noticeLine", "/low-priority to continue now at lower priority \u{b7} uses your weekly limit"),
        status_line: line(&config, "statusLine", "Lower priority until {reset}"),
        allowance_note: line(&config, "allowanceNote", "{percent} allowance left"),
        wait_banner: line(&config, "waitBanner", "Working at lower priority \u{b7} waiting for capacity"),
        budget_exhausted: line(&config, "budgetExhaustedCopy", "You've used this week's lower-priority allowance"),
    }
}

pub fn enabled() -> bool {
    rollout(GATE).get("enabled") == Some(&Value::Bool(true))
}

pub fn config_version() -> f64 {
    rollout_version(&rollout(GATE))
}

fn cooloff_ms() -> f64 {
    let minutes = match rollout(GATE).get("cooloffMinutes").and_then(Value::as_f64) {
        Some(m) if m.is_finite() => m.clamp(0.0, COOLOFF_MAX_MINUTES),
        _ => COOLOFF_MINUTES,
    };
    (minutes * 60_000.0).round()
}

fn header<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name).and_then(|v| v.to_str().ok())
}

pub fn offer(headers: &HeaderMap) -> Option<String> {
    header(headers, "anthropic-ratelimit-unified-slow-offer").filter(|v| matches!(*v, "treatment" | "control")).map(str::to_string)
}

pub fn status(headers: &HeaderMap) -> Option<&'static str> {
    let value = header(headers, "anthropic-ratelimit-unified-slow-status")?;
    Some(match value {
        "active" => "active",
        "not_needed" => "not_needed",
        "slot_busy" => "slot_busy",
        "weekly_limit" => "weekly_limit",
        "budget_exhausted" => "budget_exhausted",
        "ineligible" => "ineligible",
        "off" => "off",
        _ => "unrecognized",
    })
}

fn number(headers: &HeaderMap, name: &str) -> Option<f64> {
    let text = header(headers, name)?;
    if text.trim().is_empty() {
        return None;
    }
    let value = crate::quota_state::js_number(text);
    (value.is_finite() && value >= 0.0).then_some(value)
}

pub fn retry_after(headers: &HeaderMap) -> Option<f64> {
    number(headers, "anthropic-ratelimit-unified-slow-retry-after")
}

pub fn max_wait(headers: &HeaderMap) -> Option<f64> {
    number(headers, "anthropic-ratelimit-unified-slow-max-wait")
}

fn budget_utilization(headers: &HeaderMap) -> Option<f64> {
    number(headers, "anthropic-ratelimit-unified-slow-budget-utilization").map(|v| v.min(1.0))
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Offer {
    pub arm: Option<String>,
    pub retry_after_seconds: Option<f64>,
    pub max_wait_seconds: Option<f64>,
}

pub fn offer_of(headers: &HeaderMap) -> Offer {
    match offer(headers) {
        None => Offer::default(),
        Some(arm) => Offer { arm: Some(arm), retry_after_seconds: retry_after(headers), max_wait_seconds: max_wait(headers) },
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum End {
    Reset,
    User,
    ConversationReset,
    AccountSwitch,
    ExtraUsage,
    Weekly,
    Budget,
    Off,
    Ineligible,
    Wall,
    MaxWait,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Phase {
    Idle,
    Active { resets_at_seconds: f64, accepted_at_ms: f64 },
}

struct State {
    phase: Phase,
    arm: Option<String>,
    retry_after_ms: f64,
    max_wait_ms: f64,
    requests_served: u64,
    requests_served_standard: u64,
    total_wait_ms: f64,
    budget_utilization: Option<f64>,
    budget_observed_ms: f64,
    budget_spent_until_s: Option<f64>,
    stopped_wall_resets_at_s: Option<f64>,
    cooling_off_until_ms: Option<f64>,
    resumed: bool,
    shown_wall: Option<f64>,
    events: Vec<Event>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Event {
    Accepted { resumed: bool },
    Ended(End),
}

static STATE: Mutex<Option<State>> = Mutex::new(None);

fn with<T>(f: impl FnOnce(&mut State) -> T) -> T {
    let mut guard = STATE.lock().unwrap_or_else(|e| e.into_inner());
    f(guard.get_or_insert_with(|| State {
        phase: Phase::Idle,
        arm: None,
        retry_after_ms: RETRY_AFTER_MS,
        max_wait_ms: MAX_WAIT_MS,
        requests_served: 0,
        requests_served_standard: 0,
        total_wait_ms: 0.0,
        budget_utilization: None,
        budget_observed_ms: 0.0,
        budget_spent_until_s: None,
        stopped_wall_resets_at_s: None,
        cooling_off_until_ms: None,
        resumed: false,
        shown_wall: None,
        events: Vec::new(),
    }))
}

pub fn active() -> bool {
    with(|s| matches!(s.phase, Phase::Active { .. }))
}

pub fn phase() -> Phase {
    with(|s| s.phase)
}

pub fn active_now(now_ms: f64) -> bool {
    expire(now_ms);
    active()
}

fn expire(now_ms: f64) -> bool {
    let due = with(|s| match s.phase {
        Phase::Active { resets_at_seconds, .. } => Some(resets_at_seconds * 1000.0 + RESET_GRACE_MS),
        Phase::Idle => None,
    });
    match due {
        Some(due) if now_ms >= due => end(End::Reset, now_ms),
        _ => false,
    }
}

pub fn budget_spent(now_ms: f64) -> bool {
    with(|s| s.budget_spent_until_s.is_some_and(|until| now_ms < until * 1000.0))
}

pub fn cooling_off_until(now_ms: f64) -> Option<f64> {
    with(|s| s.cooling_off_until_ms.filter(|until| now_ms < *until))
}

fn left_percent(utilization: Option<f64>) -> Option<i64> {
    utilization.map(|u| (100.0 - (u * 100.0).round()).clamp(0.0, 100.0) as i64)
}

pub fn allowance_left() -> Option<i64> {
    with(|s| match s.phase {
        Phase::Active { .. } => left_percent(s.budget_utilization),
        Phase::Idle => None,
    })
}

pub fn take_event() -> Option<Event> {
    with(|s| (!s.events.is_empty()).then(|| s.events.remove(0)))
}

fn apply_timing(s: &mut State, retry_after_s: Option<f64>, max_wait_s: Option<f64>) {
    if let Some(retry) = retry_after_s.filter(|v| v.is_finite()) {
        s.retry_after_ms = (retry * 1000.0).round().clamp(RETRY_MIN_MS, RETRY_MAX_MS);
    }
    if let Some(wait) = max_wait_s.filter(|v| v.is_finite()) {
        s.max_wait_ms = (wait * 1000.0).round().clamp(MAX_WAIT_MIN_MS, MAX_WAIT_MAX_MS);
    }
}

fn start(s: &mut State, resets_at_seconds: f64, resumed: bool, now_ms: f64) {
    s.stopped_wall_resets_at_s = None;
    s.resumed = resumed;
    s.requests_served = 0;
    s.requests_served_standard = 0;
    s.total_wait_ms = 0.0;
    if !resumed {
        s.budget_utilization = None;
        s.budget_observed_ms = 0.0;
    }
    s.phase = Phase::Active { resets_at_seconds, accepted_at_ms: now_ms };
    s.events.push(Event::Accepted { resumed });
}

pub fn accept(resets_at_seconds: f64, offer: &Offer, now_ms: f64) -> bool {
    with(|s| {
        if matches!(s.phase, Phase::Active { .. }) {
            return false;
        }
        s.arm = offer.arm.clone();
        s.retry_after_ms = RETRY_AFTER_MS;
        s.max_wait_ms = MAX_WAIT_MS;
        apply_timing(s, offer.retry_after_seconds, offer.max_wait_seconds);
        start(s, resets_at_seconds, false, now_ms);
        true
    })
}

pub fn resumable(now_ms: f64) -> Option<f64> {
    with(|s| match s.phase {
        Phase::Active { .. } => None,
        Phase::Idle => s.stopped_wall_resets_at_s.filter(|at| at * 1000.0 > now_ms),
    })
}

pub fn resume(now_ms: f64) -> bool {
    with(|s| {
        let at = s.stopped_wall_resets_at_s.filter(|at| at * 1000.0 > now_ms);
        match (s.phase, at) {
            (Phase::Idle, Some(at)) => {
                start(s, at, true, now_ms);
                true
            }
            _ => false,
        }
    })
}

pub fn end(reason: End, now_ms: f64) -> bool {
    with(|s| {
        let Phase::Active { resets_at_seconds, .. } = s.phase else {
            if reason != End::User {
                s.stopped_wall_resets_at_s = None;
            }
            return false;
        };
        if reason == End::MaxWait {
            let cooloff = cooloff_ms();
            s.cooling_off_until_ms = (cooloff > 0.0).then_some(now_ms + cooloff);
        }
        s.stopped_wall_resets_at_s = (reason == End::User).then_some(resets_at_seconds);
        s.phase = Phase::Idle;
        s.events.push(Event::Ended(reason));
        true
    })
}

fn observe_budget(s: &mut State, headers: &HeaderMap, now_ms: f64) {
    apply_timing(s, retry_after(headers), max_wait(headers));
    if let Some(utilization) = budget_utilization(headers) {
        if now_ms >= s.budget_observed_ms {
            s.budget_observed_ms = now_ms;
            s.budget_utilization = Some(utilization);
        }
    }
}

pub fn observe_response(headers: &HeaderMap, now_ms: f64) {
    let status = status(headers);
    let extra_usage = status == Some("ineligible") && header(headers, OVERAGE_IN_USE) == Some("true");
    let phase = phase();
    let Phase::Active { resets_at_seconds, .. } = phase else {
        if extra_usage && with(|s| s.stopped_wall_resets_at_s.is_some()) {
            end(End::ExtraUsage, now_ms);
        }
        return;
    };
    let five_hour = header(headers, FIVE_HOUR_RESET).map_or(f64::NAN, crate::quota_state::js_number);
    if five_hour.is_finite() && five_hour >= resets_at_seconds + RESET_SLACK_S {
        end(End::Reset, now_ms);
        return;
    }
    match status {
        Some("active") => with(|s| {
            observe_budget(s, headers, now_ms);
            s.requests_served += 1;
        }),
        Some("not_needed") => with(|s| {
            observe_budget(s, headers, now_ms);
            s.requests_served_standard += 1;
        }),
        _ if extra_usage => {
            end(End::ExtraUsage, now_ms);
        }
        _ => {}
    }
}

fn ending(status: Option<&str>, main_query: bool, names_limit: bool) -> Option<End> {
    match status {
        Some("weekly_limit") => Some(End::Weekly),
        Some("budget_exhausted") => Some(End::Budget),
        Some("off") => Some(End::Off),
        Some("ineligible") => main_query.then_some(End::Ineligible),
        Some("slot_busy") => None,
        _ => (main_query && names_limit).then_some(End::Wall),
    }
}

fn remember_budget(s: &mut State, headers: &HeaderMap, now_ms: f64) {
    let read = |name: &str| header(headers, name).map_or(f64::NAN, crate::quota_state::js_number);
    let mut until = read(BUDGET_RESET);
    if !(until.is_finite() && until != 0.0) {
        until = read(WEEKLY_RESET);
    }
    if until.is_finite() && until > 0.0 {
        s.budget_spent_until_s = Some(until.min(now_ms / 1000.0 + BUDGET_MEMORY_S).round());
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Wait {
    pub since_ms: f64,
    pub attempts: u32,
    pub next_try_at_ms: f64,
}

pub struct Failure<'a> {
    pub headers: Option<&'a HeaderMap>,
    pub rate_limited: bool,
    pub names_limit: bool,
    pub capacity_error: bool,
    pub main_query: bool,
    pub retryable_source: bool,
    pub marked_at_dispatch: bool,
}

pub fn on_failure(failure: &Failure<'_>, wait: &mut Option<Wait>, now_ms: f64) -> Option<(f64, u32)> {
    if !failure.marked_at_dispatch {
        return None;
    }
    let status = failure.headers.and_then(status);
    let ends = if failure.rate_limited { ending(status, failure.main_query, failure.names_limit) } else { None };
    let Phase::Active { accepted_at_ms, .. } = phase() else {
        if let (Some(reason), true) = (ends, with(|s| s.stopped_wall_resets_at_s.is_some())) {
            finish(reason, failure.headers, now_ms);
        }
        return None;
    };
    if let Some(headers) = failure.headers {
        with(|s| observe_budget(s, headers, now_ms));
    }
    if let Some(reason) = ends {
        finish(reason, failure.headers, now_ms);
        return None;
    }
    let slot_busy = failure.rate_limited && status == Some("slot_busy");
    let capacity = failure.capacity_error && matches!(status, Some("active") | None);
    if !slot_busy && !capacity || !failure.retryable_source {
        return None;
    }
    let current = wait.filter(|w| w.since_ms >= accepted_at_ms).unwrap_or(Wait { since_ms: now_ms, attempts: 0, next_try_at_ms: now_ms });
    let waited = (now_ms - current.since_ms).max(0.0);
    let (retry_after, max_wait) = with(|s| (s.retry_after_ms, s.max_wait_ms));
    if waited >= max_wait {
        *wait = None;
        end(End::MaxWait, now_ms);
        return None;
    }
    let unit = (now_ms * 7919.0).fract().abs() * 2.0 - 1.0;
    let delay = (retry_after * (1.0 + unit * JITTER)).round();
    let next = Wait { since_ms: current.since_ms, attempts: current.attempts + 1, next_try_at_ms: now_ms + delay };
    *wait = Some(next);
    Some((delay, next.attempts))
}

fn finish(reason: End, headers: Option<&HeaderMap>, now_ms: f64) {
    if reason == End::Budget {
        if let Some(headers) = headers {
            with(|s| remember_budget(s, headers, now_ms));
        }
    }
    end(reason, now_ms);
}

pub fn served(wait: &mut Option<Wait>, now_ms: f64) {
    let Some(current) = wait.take() else { return };
    with(|s| {
        let Phase::Active { accepted_at_ms, .. } = s.phase else { return };
        if current.since_ms < accepted_at_ms {
            return;
        }
        let late = now_ms - current.next_try_at_ms > LATE_MS;
        s.total_wait_ms += ((if late { current.next_try_at_ms } else { now_ms }) - current.since_ms).max(0.0);
    });
}

pub fn request_header(now_ms: f64) -> Option<(&'static str, &'static str)> {
    active_now(now_ms).then_some(REQUEST_HEADER)
}

pub fn offered(limits: &Limits, offer: &Offer, now_ms: f64) -> bool {
    super::wall_capable()
        && limits.blocks_until_reset()
        && limits.rate_limit_type.as_deref() == Some("five_hour")
        && offer.arm.as_deref() == Some("treatment")
        && limits.resets_at.is_some_and(|at| at * 1000.0 > now_ms)
        && !budget_spent(now_ms)
        && cooling_off_until(now_ms).is_none()
        && !active()
        && enabled()
}

pub fn resume_offered(limits: &Limits, now_ms: f64) -> bool {
    let Some(at) = resumable(now_ms) else { return false };
    let conflicting = match crate::auto_resume::phase() {
        crate::auto_resume::Phase::Idle => false,
        crate::auto_resume::Phase::Armed { resets_at, .. } => resets_at != at,
        crate::auto_resume::Phase::Stale => true,
    };
    super::wall_capable()
        && limits.status != "rejected"
        && !conflicting
        && !budget_spent(now_ms)
        && cooling_off_until(now_ms).is_none()
        && enabled()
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Accepted {
    Accepted,
    Resumed,
    Unavailable,
}

pub fn take(limits: &Limits, offer: &Offer, now_ms: f64) -> Accepted {
    if offered(limits, offer, now_ms) {
        let Some(at) = limits.resets_at else { return Accepted::Unavailable };
        crate::auto_resume::cancel(crate::auto_resume::Cancel::LowPriority);
        if !accept(at, offer, now_ms) {
            return Accepted::Unavailable;
        }
        crate::auto_resume::queue_auto_continue();
        return Accepted::Accepted;
    }
    if resume_offered(limits, now_ms) {
        let armed = crate::auto_resume::armed();
        if armed {
            crate::auto_resume::cancel(crate::auto_resume::Cancel::LowPriority);
        }
        if !resume(now_ms) {
            return Accepted::Unavailable;
        }
        if armed {
            crate::auto_resume::queue_auto_continue();
        }
        return Accepted::Resumed;
    }
    Accepted::Unavailable
}

pub fn accepted_text(outcome: Accepted) -> String {
    let until = match phase() {
        Phase::Active { resets_at_seconds, .. } => crate::quota_state::reset_time(resets_at_seconds, false, true, false),
        Phase::Idle => None,
    };
    let until = until.map_or_else(|| "until your limit resets".to_string(), |at| format!("until your limit resets at {at}"));
    let lead = if outcome == Accepted::Resumed {
        format!("Lower-priority mode is back on {until}")
    } else {
        format!("Continuing now at lower priority {until}")
    };
    format!(
        "{lead}. Your weekly limit still applies, and responses may pause while waiting for spare capacity. Run /{COMMAND} to stop."
    )
}

pub fn unavailable_text(now_ms: f64) -> String {
    if budget_spent(now_ms) {
        return format!("{}. Lower-priority mode is offered again after your weekly limit resets.", copy().budget_exhausted);
    }
    if let Some(until) = cooling_off_until(now_ms) {
        let at = crate::quota_state::reset_time((until / 1000.0).ceil(), false, true, false).unwrap_or_else(|| "later".into());
        return format!(
            "Lower-priority mode is taking a break until {at}, after waiting too long for spare capacity. Try /{COMMAND} again then."
        );
    }
    "Lower-priority mode isn't available right now.".into()
}

pub fn stopped_text(limits: &Limits, offer: &Offer, now_ms: f64) -> String {
    let again = if offered(limits, offer, now_ms) || resume_offered(limits, now_ms) {
        format!("; run /{COMMAND} again to turn it back on")
    } else {
        String::new()
    };
    format!("Lower-priority mode is off. New messages wait for your usage limit as usual{again}.")
}

pub fn command(limits: &Limits, offer: &Offer) -> String {
    let now = super::now_ms();
    if active() {
        end(End::User, now);
        return stopped_text(limits, offer, now);
    }
    match take(limits, offer, now) {
        Accepted::Unavailable => unavailable_text(now),
        outcome => accepted_text(outcome),
    }
}

pub fn command_enabled() -> bool {
    super::subscriber() && (active() || enabled())
}

pub fn status_text() -> Option<String> {
    let Phase::Active { resets_at_seconds, .. } = phase() else { return None };
    let copy = copy();
    let reset = crate::quota_state::reset_time(resets_at_seconds, false, true, false).unwrap_or_default();
    let mut text = copy.status_line.replace("{reset}", &reset);
    if let Some(left) = allowance_left() {
        text.push_str(super::SEP);
        text.push_str(&copy.allowance_note.replace("{percent}", &format!("{left}%")));
    }
    Some(text)
}

pub fn on_session_switch() {
    end(End::ConversationReset, super::now_ms());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refusal_status_ends_mode() {
        assert_eq!(ending(Some("weekly_limit"), false, false), Some(End::Weekly));
        assert_eq!(ending(Some("ineligible"), false, true), None);
        assert_eq!(ending(None, true, true), Some(End::Wall));
        assert_eq!(ending(Some("slot_busy"), true, true), None);
    }

    #[test]
    fn allowance_rounds_left() {
        assert_eq!(left_percent(Some(0.604)), Some(40));
        assert_eq!(left_percent(Some(1.0)), Some(0));
    }
}
