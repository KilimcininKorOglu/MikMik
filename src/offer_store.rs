use std::sync::Mutex;
use std::time::Duration;

use serde_json::{json, Value};

use crate::quota_state::{self, Limits};

const MAX_FAILURES: u32 = 3;
const ASK_TIMEOUT: Duration = Duration::from_secs(12);
const ANSWER_TTL_MS: f64 = 600_000.0;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum OfferKind {
    PctOff,
    ExtraCredit,
}

#[derive(Clone, Debug)]
pub(crate) struct Status {
    pub active: bool,
    pub kind: Option<OfferKind>,
    pub headline_pct: i64,
    pub days_left: Option<i64>,
    pub redeemed: bool,
}

#[derive(Clone, PartialEq, Debug)]
struct Wall {
    key: String,
    account: String,
}

#[derive(Clone, Debug)]
enum Phase {
    Idle,
    Asking { wall: Wall, standing: Option<Option<Status>> },
    Answered { wall: Wall, status: Option<Status>, answered_at_ms: f64 },
    Failed { wall: Wall, failures: u32 },
}

static STATE: Mutex<Phase> = Mutex::new(Phase::Idle);

fn with<T>(f: impl FnOnce(&mut Phase) -> T) -> T {
    f(&mut STATE.lock().unwrap_or_else(|error| error.into_inner()))
}

fn account() -> String {
    let account = crate::config::global_oauth_account().unwrap_or(Value::Null);
    let text = |key: &str| account.get(key).and_then(Value::as_str).unwrap_or_default().to_string();
    format!("{}|{}", text("accountUuid"), text("organizationUuid"))
}

fn wall(key: String) -> Wall {
    Wall { key, account: account() }
}

fn wall_key(limits: &Limits) -> Option<String> {
    let kind = limits.rate_limit_type.as_ref().filter(|_| limits.blocks_until_reset())?;
    Some(format!("{kind}:{}", js_number(limits.resets_at?)))
}

fn js_number(value: f64) -> String {
    if value.fract() == 0.0 && value.abs() < 1e21 {
        format!("{}", value as i64)
    } else {
        format!("{value}")
    }
}

fn offers_on() -> bool {
    let enabled = crate::config::growthbook_feature("tengu_starry_waterfall")
        .is_some_and(|config| config.get("enabled") == Some(&Value::Bool(true)));
    let essential_only = crate::env_registry::js_truthy("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC");
    enabled && !essential_only && crate::policy_limits::allowed("allow_promo_offers")
}

fn cli_surface() -> bool {
    crate::tools::remote_trigger::claude_ai_subscriber()
        && crate::config::global_oauth_account().and_then(|account| account.get("billingType").cloned())
            != Some(json!("usage_based"))
        && crate::cloud::first_party_base_url()
        && !crate::bg_rv::background_session()
}

fn known() -> Option<Option<Status>> {
    with(|phase| {
        let current = account();
        match phase {
            Phase::Asking { wall, standing } if wall.account == current => standing.clone(),
            Phase::Answered { wall, status, .. } if wall.account == current => Some(status.clone()),
            _ => None,
        }
    })
}

fn running() -> Option<Status> {
    let status = known().flatten()?;
    let live = status.active
        && !status.redeemed
        && status.kind.is_some()
        && status.headline_pct > 0
        && status.days_left.is_some_and(|days| days > 0);
    (live && offers_on()).then_some(status)
}

pub(crate) fn offer_text(key: &str, fallback: &str, pct: i64, days_left: Option<i64>) -> Option<String> {
    let config = crate::config::growthbook_feature("tengu_starry_waterfall").filter(Value::is_object);
    let mut text = config
        .as_ref()
        .and_then(|config| config.get(key))
        .and_then(Value::as_str)
        .filter(|text| !text.trim().is_empty())
        .unwrap_or(fallback)
        .to_string();
    match days_left.filter(|days| *days > 0) {
        None => {
            let kept: Vec<&str> = text.split(" \u{b7} ").filter(|part| !part.contains("{days}")).collect();
            if !kept.is_empty() {
                text = kept.join(" \u{b7} ");
            }
            text = text.replace("{days}", "").trim().to_string();
        }
        Some(days) => {
            let left = if days == 1 { "1 day".to_string() } else { format!("{days} days") };
            text = text.replace("{days}", &left);
        }
    }
    one_line(&text.replace("{pct}", &pct.to_string()))
}

pub(crate) fn one_line(text: &str) -> Option<String> {
    let cleaned: String = text
        .chars()
        .map(|ch| {
            let format = matches!(ch, '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2060}'..='\u{2064}' | '\u{feff}' | '\u{fe00}'..='\u{fe0f}');
            if ch.is_control() || format { ' ' } else { ch }
        })
        .collect();
    let joined = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    if joined.is_empty() {
        return None;
    }
    if joined.chars().count() <= 200 {
        return Some(joined);
    }
    Some(format!("{}\u{2026}", joined.chars().take(199).collect::<String>()))
}

fn wording(status: &Status, pct_off: (&str, &str), extra_credit: (&str, &str)) -> Option<String> {
    let (key, fallback) = if status.kind == Some(OfferKind::PctOff) { pct_off } else { extra_credit };
    offer_text(key, fallback, status.headline_pct, status.days_left)
}

pub(crate) fn menu_suffix() -> Option<String> {
    let status = running()?;
    wording(
        &status,
        ("menuSuffixPctOff", "at least {pct}% off \u{b7} {days} left"),
        ("menuSuffixExtraCredit", "get at least {pct}% extra credit \u{b7} {days} left"),
    )
}

pub(crate) fn limit_hint() -> Option<String> {
    let status = running()?;
    wording(
        &status,
        ("hintPctOff", "Usage credits are at least {pct}% off \u{b7} {days} left \u{b7} /usage-credits"),
        ("hintExtraCredit", "Buy usage credits and get at least {pct}% extra \u{b7} {days} left \u{b7} /usage-credits"),
    )
}

pub(crate) fn frame_offer() -> Option<Value> {
    let status = running()?;
    let label = wording(
        &status,
        ("bannerPillPctOff", "At least {pct}% off usage credits \u{b7} {days} left"),
        ("bannerPillExtraCredit", "At least {pct}% extra usage credits \u{b7} {days} left"),
    )?;
    let kind = if status.kind == Some(OfferKind::PctOff) { "pct_off" } else { "extra_credit" };
    Some(json!({ "kind": kind, "headlinePct": status.headline_pct, "daysLeft": status.days_left, "label": label }))
}

pub(crate) fn failed() -> bool {
    with(|phase| matches!(phase, Phase::Failed { .. }))
}

pub(crate) fn ask_at_wall(limits: &Limits) {
    if !offers_on() || !cli_surface() {
        return;
    }
    if let Some(key) = wall_key(limits) {
        ask(key, "cli_menu");
    }
}

pub(crate) fn retry_at_wall(limits: &Limits) -> bool {
    let Some(key) = wall_key(limits).filter(|_| offers_on() && cli_surface()) else { return false };
    let wall = wall(key.clone());
    let again = with(|phase| matches!(phase, Phase::Failed { wall: failed, failures } if *failed == wall && *failures < MAX_FAILURES));
    if again {
        ask(key, "cli_menu");
    }
    again
}

pub(crate) fn ask_for_banner(limits: &Limits) {
    let vscode = crate::runtime_env::var("CLAUDE_CODE_ENTRYPOINT").as_deref() == Ok("claude-vscode");
    let surface = crate::tools::remote_trigger::claude_ai_subscriber()
        && crate::config::global_oauth_account().and_then(|account| account.get("billingType").cloned())
            != Some(json!("usage_based"))
        && crate::cloud::first_party_base_url();
    if !offers_on() || !vscode || !surface {
        return;
    }
    if let Some(key) = wall_key(limits) {
        ask(key, "ide_banner");
    }
}

pub(crate) fn purchased(used_offer: bool) {
    let redeem = |status: &mut Status| {
        if used_offer && status.active {
            status.active = false;
            status.redeemed = true;
        }
    };
    with(|phase| match phase {
        Phase::Answered { status: Some(status), answered_at_ms, .. } => {
            *answered_at_ms = 0.0;
            redeem(status);
        }
        Phase::Asking { standing: Some(Some(status)), .. } => redeem(status),
        _ => {}
    });
}

fn ask(key: String, surface: &'static str) {
    let wall = wall(key);
    let now = quota_state::now_ms();
    let failures = with(|phase| {
        let failures = match phase {
            Phase::Answered { wall: answered, answered_at_ms, .. } if *answered == wall => {
                if now - *answered_at_ms < ANSWER_TTL_MS {
                    return None;
                }
                0
            }
            Phase::Asking { wall: asking, .. } if asking.account == wall.account => return None,
            Phase::Failed { wall: failed, failures } if *failed == wall => {
                if *failures >= MAX_FAILURES {
                    return None;
                }
                *failures
            }
            _ => 0,
        };
        let standing = match phase {
            Phase::Asking { wall, standing } if wall.account == account() => standing.clone(),
            Phase::Answered { wall, status, .. } if wall.account == account() => Some(status.clone()),
            _ => None,
        };
        *phase = Phase::Asking { wall: wall.clone(), standing };
        Some(failures)
    });
    let Some(failures) = failures else { return };
    tokio::spawn(async move {
        let answer = tokio::time::timeout(ASK_TIMEOUT, read(surface)).await.unwrap_or(Answer::Failed);
        settle(wall, failures, answer);
    });
}

enum Answer {
    Status(Option<Status>),
    Failed,
}

async fn read(surface: &str) -> Answer {
    let profile = crate::oauth::load().is_some_and(|stored| stored.scopes.iter().any(|scope| scope == "user:profile"));
    if !profile {
        return Answer::Status(None);
    }
    let Some(token) = crate::cloud::claude_ai_token() else { return Answer::Failed };
    match crate::usage_credits::usage_read(&token, &format!("?starry_waterfall={surface}&skip_spend=1"), false).await {
        Ok(body) => {
            const FIELDS: [&str; 9] = [
                "five_hour",
                "seven_day",
                "seven_day_oauth_apps",
                "seven_day_opus",
                "seven_day_sonnet",
                "cinder_cove",
                "wattle_ember",
                "extra_usage",
                "limits",
            ];
            if !body.as_object().is_some_and(|object| FIELDS.iter().any(|field| object.contains_key(*field))) {
                return Answer::Failed;
            }
            Answer::Status(parse(body.get("starry_waterfall")))
        }
        Err(Some(401 | 403)) => Answer::Status(None),
        Err(_) => Answer::Failed,
    }
}

fn parse(raw: Option<&Value>) -> Option<Status> {
    let raw = raw.filter(|raw| !raw.is_null())?.as_object()?;
    raw.get("eligible")?.as_bool()?;
    let whole = |key: &str, min: f64, max: f64| {
        raw.get(key).and_then(Value::as_f64).filter(|n| n.fract() == 0.0 && *n >= min && *n <= max).map(|n| n as i64)
    };
    let kind = match raw.get("kind").and_then(Value::as_str) {
        Some("pct_off") => Some(OfferKind::PctOff),
        Some("extra_credit") => Some(OfferKind::ExtraCredit),
        _ => None,
    };
    let kind_set = matches!(raw.get("kind").and_then(Value::as_str), Some("none" | "pct_off" | "extra_credit"));
    Some(Status {
        active: raw.get("active").and_then(Value::as_bool).unwrap_or(false) && kind_set,
        kind,
        headline_pct: whole("headline_pct", 0.0, 300.0).unwrap_or(0),
        days_left: whole("days_left", 0.0, f64::MAX),
        redeemed: raw.get("redeemed").and_then(Value::as_bool).unwrap_or(false),
    })
}

fn settle(wall: Wall, failures: u32, answer: Answer) {
    with(|phase| {
        let Phase::Asking { wall: asking, standing } = phase else { return };
        if *asking != wall {
            return;
        }
        let now = quota_state::now_ms();
        *phase = match (answer, standing.take()) {
            (Answer::Status(status), _) => Phase::Answered { wall, status, answered_at_ms: now },
            (Answer::Failed, Some(status)) => Phase::Answered { wall, status, answered_at_ms: now },
            (Answer::Failed, None) => Phase::Failed { wall, failures: failures + 1 },
        };
    });
}
