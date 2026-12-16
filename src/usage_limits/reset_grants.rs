use std::sync::Mutex;

use serde_json::{json, Value};

use super::{fill, grant_id, limit_name, line, one_of, parse_ms, read_usage, reset_rate_limits, rollout, rollout_version, token_id, when, within, Fill, UsageOutcome, UsageRead, SEP};
use crate::api::ApiClient;
use crate::quota_state::Limits;

const GATE: &str = "tengu_cedar_ember";
pub const COMMAND: &str = "limit-reset";
const PROGRAM: &str = "cedar_ember";
const CLAIM_TIMEOUT_MS: u64 = 25_000;
const CLAIM_DEADLINE_MS: u64 = 35_000;
const MAX_FAILURES: u32 = 3;
const ASK_TIMEOUT_MS: u64 = 12_000;
const WALL_TTL_MS: f64 = 600_000.0;
const COMMAND_TTL_MS: f64 = 20_000.0;
const UNSETTLED_MS: f64 = 600_000.0;
const UNUSED_CACHE_MS: f64 = 259_200_000.0;

const WINDOWS: [&str; 8] = [
    "five_hour", "seven_day", "seven_day_overage_included", "seven_day_opus", "seven_day_sonnet", "seven_day_cowork", "seven_day_omelette", "seven_day_oauth_apps",
];
const WALL_WINDOWS: [&str; 5] = ["five_hour", "seven_day", "seven_day_overage_included", "seven_day_opus", "seven_day_sonnet"];

pub struct ResetCopy {
    pub label: String,
    pub notice_line: String,
    pub notice_line_many: String,
    pub fable_at_weekly_suffix: String,
    pub choose_title: String,
    pub kept_choice_line: String,
    pub no_kind_line: String,
    pub spent_line: String,
    pub confirm_title: String,
    pub confirm_body: String,
    pub confirm_detail: String,
    pub confirm_yes: String,
    pub confirm_no: String,
    pub success_line: String,
    pub kept_line: String,
    pub kept_anytime_line: String,
    pub unavailable_line: String,
    pub unconfirmed_line: String,
    pub unconfirmed_anytime_line: String,
    pub still_unconfirmed_line: String,
    pub early_line: String,
    pub early_no_number_line: String,
}

pub fn copy() -> ResetCopy {
    let c = rollout(GATE);
    ResetCopy {
        label: line(&c, "label", "Use a {kind} ({left} left, until {date})"),
        notice_line: line(&c, "noticeLine", "/limit-reset to use your {kind} \u{b7} {left} left \u{b7} use by {date}"),
        notice_line_many: line(&c, "noticeLineMany", "/limit-reset \u{b7} {held} \u{b7} first expires {date}"),
        fable_at_weekly_suffix: line(&c, "fableAtWeeklySuffix", "frees up only what Fable used this week"),
        choose_title: line(&c, "chooseTitle", "Which reset do you want to use?"),
        kept_choice_line: line(&c, "keptChoiceLine", "Resets kept \u{b7} run /limit-reset when you want one \u{b7} first expires {deadline}"),
        no_kind_line: line(&c, "noKindLine", "No {kind} to use"),
        spent_line: line(&c, "spentLine", "Reset used \u{b7} {resets} left"),
        confirm_title: line(&c, "confirmTitle", "Use a {kind}?"),
        confirm_body: line(&c, "confirmBody", "Refills your {limits} now \u{b7} {returns} \u{b7} your weekly reset day stays {week}"),
        confirm_detail: line(&c, "confirmDetail", "{kindResets} left \u{b7} use by {deadline}"),
        confirm_yes: line(&c, "confirmYes", "Yes, use my {kind}"),
        confirm_no: line(&c, "confirmNo", "No, keep it"),
        success_line: line(&c, "successLine", "{done} \u{b7} your weekly reset day stays {week} \u{b7} {kindResets} left"),
        kept_line: line(&c, "keptLine", "{Kind} kept \u{b7} run /limit-reset at a limit to use it \u{b7} use by {deadline}"),
        kept_anytime_line: line(&c, "keptAnytimeLine", "{Kind} kept \u{b7} run /limit-reset whenever you want to use it \u{b7} use by {deadline}"),
        unavailable_line: line(&c, "unavailableLine", "Couldn't reset your limits \u{b7} nothing was used \u{b7} try again in a moment"),
        unconfirmed_line: line(&c, "unconfirmedLine", "Couldn't confirm the reset went through \u{b7} if you're still at the limit in a moment, try again"),
        unconfirmed_anytime_line: line(
            &c,
            "unconfirmedAnytimeLine",
            "Couldn't confirm the reset went through \u{b7} check /usage in a moment \u{b7} if your limits weren't refilled, run /limit-reset again",
        ),
        still_unconfirmed_line: line(
            &c,
            "stillUnconfirmedLine",
            "Still couldn't confirm your reset \u{b7} nothing more was used \u{b7} if your limits aren't refilled in a few minutes, contact support",
        ),
        early_line: line(&c, "earlyLine", "You still have {percent}% of your {limit} left \u{2014} use your {kind} anyway?"),
        early_no_number_line: line(&c, "earlyNoNumberLine", "You haven't reached a limit yet \u{2014} use your {kind} anyway?"),
    }
}

pub fn enabled() -> bool {
    rollout(GATE).get("enabled") == Some(&Value::Bool(true))
}

fn auto_continue() -> bool {
    rollout(GATE).get("autoContinue") != Some(&Value::Bool(false))
}

pub fn config_version() -> f64 {
    rollout_version(&rollout(GATE))
}

pub fn description() -> &'static str {
    if enabled() {
        "Use an available limit reset and keep working"
    } else {
        "Reset your 5-hour limit now and keep working; once a week, still counts toward your weekly limit"
    }
}

pub fn argument_hint() -> Option<&'static str> {
    enabled().then_some("[fable|full|5-hour|weekly]")
}

pub fn command_enabled() -> bool {
    super::subscriber() && (super::juniper_tide::enabled() || enabled())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Session,
    Weekly,
    Fable,
    Full,
}

const KINDS: [Kind; 4] = [Kind::Session, Kind::Weekly, Kind::Fable, Kind::Full];

impl Kind {
    pub fn id(self) -> &'static str {
        match self {
            Kind::Session => "session",
            Kind::Weekly => "weekly",
            Kind::Fable => "fable",
            Kind::Full => "full",
        }
    }

    fn index(self) -> i64 {
        KINDS.iter().position(|k| *k == self).unwrap_or(0) as i64
    }

    pub fn name(self) -> &'static str {
        match self {
            Kind::Session => "5-hour reset",
            Kind::Fable => "Fable reset",
            Kind::Full => "full reset",
            Kind::Weekly => "weekly reset",
        }
    }

    fn returns(self) -> Option<&'static str> {
        (self == Kind::Fable).then_some("returns what Fable used to your weekly limit")
    }

    fn done(self) -> &'static str {
        match self {
            Kind::Session => "5-hour limit reset",
            Kind::Fable => "Fable reset used \u{b7} what Fable used is back in your weekly limit",
            Kind::Full => "Limits reset",
            Kind::Weekly => "Weekly limits reset",
        }
    }
}

pub fn kind_resets(kind: Kind, count: i64) -> String {
    let name = if kind == Kind::Session { "five-hour reset" } else { kind.name() };
    match count {
        0 => format!("no {name}s"),
        1 => format!("1 {name}"),
        n => format!("{n} {name}s"),
    }
}

pub fn held_text(held: &[(Kind, i64)]) -> String {
    let parts: Vec<String> = held
        .iter()
        .map(|(kind, count)| {
            let one = kind_resets(*kind, 1);
            let bare = one.strip_prefix("1 ").unwrap_or(&one);
            format!("{count} {}", bare.strip_suffix(" reset").unwrap_or(bare))
        })
        .collect();
    format!("{} resets", parts.join(", "))
}

#[derive(Clone, Debug, PartialEq)]
pub struct Grant {
    pub id: String,
    pub label: String,
    pub resets_total: i64,
    pub resets_left: i64,
    pub starts_at: Option<String>,
    pub ends_at: Option<String>,
    pub clears: Vec<String>,
    pub paused: bool,
    pub usable_now: bool,
    pub use_requires_limit: bool,
    pub percent_used: Vec<(String, i64)>,
    pub blocking: Vec<String>,
    pub kind: Option<Kind>,
    pub gives_back_weekly: bool,
    pub unavailable_reason: Option<String>,
}

fn windows(value: Option<&Value>) -> Vec<String> {
    value
        .and_then(Value::as_array)
        .map(|list| list.iter().filter_map(Value::as_str).filter(|w| WINDOWS.contains(w)).map(str::to_string).collect())
        .unwrap_or_default()
}

fn flag(value: &Value, key: &str, fallback: bool) -> bool {
    value.get(key).and_then(Value::as_bool).unwrap_or(fallback)
}

pub fn parse_grant(value: &Value) -> Option<Grant> {
    let id = value.get("id").and_then(Value::as_str).filter(|id| grant_id(id));
    let left = super::whole(value, "resets_left");
    let (Some(id), Some(resets_left)) = (id, left) else {
        super::debug("[cedar-ember] ignoring a malformed grant: id and resets_left are required");
        return None;
    };
    let percent_used = match value.get("percent_used").and_then(Value::as_object) {
        Some(map) => WINDOWS
            .iter()
            .filter_map(|w| map.get(*w).and_then(Value::as_f64).filter(|n| n.fract() == 0.0 && (0.0..=100.0).contains(n)).map(|n| (w.to_string(), n as i64)))
            .collect(),
        None => Vec::new(),
    };
    let kind = match value.get("type").and_then(Value::as_str) {
        Some("session") => Some(Kind::Session),
        Some("weekly") => Some(Kind::Weekly),
        Some("full") => Some(Kind::Full),
        _ => None,
    };
    let reasons = ["cooldown", "blocked_five_hour", "blocked_seven_day", "blocked_opus", "blocked_sonnet", "blocked_other", "cannot_clear", "needs_limit", "unavailable"];
    Some(Grant {
        id: id.to_string(),
        label: value.get("label").and_then(Value::as_str).unwrap_or_default().to_string(),
        resets_total: super::whole(value, "resets_total").unwrap_or(0),
        resets_left,
        starts_at: value.get("starts_at").and_then(Value::as_str).map(str::to_string),
        ends_at: value.get("ends_at").and_then(Value::as_str).map(str::to_string),
        clears: windows(value.get("clears")),
        paused: flag(value, "paused", false),
        usable_now: flag(value, "usable_now", false),
        use_requires_limit: flag(value, "use_requires_limit", true),
        percent_used,
        blocking: windows(value.get("blocking")),
        kind,
        gives_back_weekly: flag(value, "gives_back_weekly", false),
        unavailable_reason: value.get("unavailable_reason").and_then(Value::as_str).filter(|r| reasons.contains(r)).map(str::to_string),
    })
}

#[derive(Clone, Debug, PartialEq)]
pub struct Status {
    pub eligible: bool,
    pub ineligible_reason: Option<String>,
    pub at_limit: bool,
    pub exhausted: Vec<String>,
    pub grants: Vec<Grant>,
    pub next_grant_id: Option<String>,
    pub weekly_resets_at: Option<String>,
    pub cooldown_until: Option<String>,
}

pub fn parse_status(block: Option<&Value>) -> Option<Status> {
    let block = block.filter(|v| !v.is_null())?;
    let Some(eligible) = block.get("eligible").and_then(Value::as_bool) else {
        super::debug("[cedar-ember] ignoring a malformed status block: eligible is required");
        return None;
    };
    let reasons = ["config_off", "tier", "seat", "mobile", "surface", "cli_version", "no_grant", "tenure", "other_experiment", "unavailable", "unknown"];
    let grants: Vec<Grant> = block.get("grants").and_then(Value::as_array).map(|list| list.iter().filter_map(parse_grant).collect()).unwrap_or_default();
    let next = block.get("next_grant_id").and_then(Value::as_str).filter(|id| grant_id(id) && grants.iter().any(|g| g.id == *id)).map(str::to_string);
    Some(Status {
        eligible,
        ineligible_reason: match block.get("ineligible_reason") {
            None | Some(Value::Null) => None,
            other => Some(one_of(other, &reasons, "unknown")),
        },
        at_limit: flag(block, "at_limit", false),
        exhausted: windows(block.get("exhausted")),
        grants,
        next_grant_id: next,
        weekly_resets_at: block.get("weekly_resets_at").and_then(Value::as_str).map(str::to_string),
        cooldown_until: block.get("cooldown_until").and_then(Value::as_str).map(str::to_string),
    })
}

pub fn kind_of(grant: &Grant) -> Kind {
    if grant.gives_back_weekly {
        return Kind::Fable;
    }
    if let Some(kind) = grant.kind {
        return kind;
    }
    let five = grant.clears.iter().any(|w| w == "five_hour");
    let other = grant.clears.iter().any(|w| w != "five_hour");
    match (five, other) {
        (true, false) => Kind::Session,
        (false, true) => Kind::Weekly,
        _ => Kind::Full,
    }
}

fn usable(grant: &Grant) -> bool {
    !grant.paused && (grant.resets_left > 0 || grant.usable_now)
}

fn clears(grant: &Grant, window: &str) -> bool {
    grant.clears.iter().any(|w| w == window)
}

fn refills(grant: &Grant, window: &str) -> bool {
    clears(grant, window) || window == "seven_day" && grant.gives_back_weekly
}

fn order(kind: Kind, window: Option<&str>) -> i64 {
    let own = match window {
        Some("five_hour") => Some(Kind::Session),
        Some("seven_day") => Some(Kind::Weekly),
        Some("seven_day_overage_included") => Some(Kind::Fable),
        _ => None,
    };
    if own == Some(kind) {
        return -1;
    }
    if window == Some("seven_day") && kind == Kind::Fable {
        return KINDS.len() as i64;
    }
    kind.index()
}

fn total_left(status: &Status) -> i64 {
    status.grants.iter().map(|g| g.resets_left).sum()
}

fn early_capable(grant: &Grant, status: &Status) -> bool {
    !grant.use_requires_limit && !status.exhausted.iter().any(|w| refills(grant, w))
}

#[derive(Clone, Debug, PartialEq)]
pub enum EarlyUse {
    Numbered { percent_left: i64, limit_name: String },
    Unnumbered,
}

fn named_window(window: &str) -> Option<String> {
    matches!(window, "five_hour" | "seven_day" | "seven_day_opus" | "seven_day_overage_included" | "seven_day_sonnet").then(|| limit_name(window))
}

fn early_use(grant: &Grant, status: &Status) -> Option<EarlyUse> {
    if !early_capable(grant, status) {
        return None;
    }
    let mut most: Option<(&str, i64)> = None;
    for window in WINDOWS {
        let used = grant.percent_used.iter().find(|(w, _)| w == window).map(|(_, p)| *p);
        if let (true, Some(used)) = (clears(grant, window), used) {
            if most.map_or(true, |(_, best)| used > best) {
                most = Some((window, used));
            }
        }
    }
    let Some((window, used)) = most else { return Some(EarlyUse::Unnumbered) };
    match named_window(window) {
        Some(name) if used < 100 => Some(EarlyUse::Numbered { percent_left: 100 - used, limit_name: name }),
        _ => Some(EarlyUse::Unnumbered),
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Offer {
    pub wall: bool,
    pub kind: Kind,
    pub grant: Grant,
    pub resets_left: i64,
    pub total_resets_left: i64,
    pub weekly_resets_at: Option<String>,
    pub ends_at_ms: Option<f64>,
    pub rate_limit_type: Option<String>,
    pub early_use: Option<EarlyUse>,
    pub at_limit: bool,
}

struct Group {
    kind: Kind,
    grants: Vec<Grant>,
    resets_left: i64,
    target: Option<(Grant, Option<f64>)>,
}

fn groups(status: &Status, window: Option<&str>, now_ms: f64) -> Vec<Group> {
    let mut out: Vec<Group> = Vec::new();
    for grant in status.grants.iter().filter(|g| usable(g)) {
        let kind = kind_of(grant);
        let index = match out.iter().position(|g| g.kind == kind) {
            Some(index) => index,
            None => {
                out.push(Group { kind, grants: Vec::new(), resets_left: 0, target: None });
                out.len() - 1
            }
        };
        let group = &mut out[index];
        group.grants.push(grant.clone());
        group.resets_left += grant.resets_left;
        let ends = parse_ms(grant.ends_at.as_deref());
        if group.target.is_none()
            && grant.usable_now
            && ends.map_or(true, |at| at > now_ms)
            && window.map_or(true, |w| refills(grant, w) && !early_capable(grant, status))
        {
            group.target = Some((grant.clone(), ends));
        }
    }
    out.sort_by_key(|g| order(g.kind, window));
    out
}

fn unusable_reason(grant: &Grant, status: &Status) -> String {
    let reason = if let Some(reason) = &grant.unavailable_reason {
        reason.clone()
    } else if status.cooldown_until.is_some() {
        "cooldown".into()
    } else if let Some(blocked) = grant.blocking.iter().find_map(|w| match w.as_str() {
        "five_hour" => Some("blocked_five_hour"),
        "seven_day" => Some("blocked_seven_day"),
        "seven_day_opus" => Some("blocked_opus"),
        "seven_day_sonnet" => Some("blocked_sonnet"),
        _ => None,
    }) {
        blocked.into()
    } else if !grant.blocking.is_empty() {
        "blocked_other".into()
    } else if status.at_limit && !status.exhausted.iter().any(|w| refills(grant, w)) {
        "cannot_clear".into()
    } else if grant.use_requires_limit {
        "needs_limit".into()
    } else {
        "unavailable".into()
    };
    let at = |window: &str| format!("can't be used while you're at your {}", limit_name(window));
    match reason.as_str() {
        "cooldown" => "try again in a minute".into(),
        "blocked_five_hour" => at("five_hour"),
        "blocked_seven_day" if grant.gives_back_weekly => NO_FABLE_USAGE.into(),
        "blocked_seven_day" => at("seven_day"),
        "blocked_opus" => at("seven_day_opus"),
        "blocked_sonnet" => at("seven_day_sonnet"),
        "blocked_other" => "can't be used while you're at another limit it doesn't refill".into(),
        "cannot_clear" => "doesn't refill the limit you've reached".into(),
        "needs_limit" => "usable once you reach a limit it refills".into(),
        _ => "can't be used right now".into(),
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Unusable {
    pub kind: Kind,
    pub resets_left: i64,
    pub reason: String,
    pub text: String,
}

fn unusable(status: &Status, window: Option<&str>, now_ms: f64) -> Vec<Unusable> {
    groups(status, window, now_ms)
        .into_iter()
        .filter(|g| g.target.is_none() && g.resets_left != 0 && !g.grants.is_empty())
        .map(|g| {
            let first = &g.grants[0];
            let reason = match window {
                Some(w) if !g.grants.iter().any(|grant| refills(grant, w)) => format!("doesn't refill your {}", limit_name(w)),
                _ => unusable_reason(first, status),
            };
            let name = g.kind.name();
            let text = format!("{}{}{SEP}{reason}", name[..1].to_uppercase(), &name[1..]);
            Unusable { kind: g.kind, resets_left: g.resets_left, reason, text }
        })
        .collect()
}

fn limits_text(grant: &Grant) -> String {
    let mut names: Vec<String> = Vec::new();
    let mut add = |name: String| {
        if !names.contains(&name) {
            names.push(name);
        }
    };
    if grant.gives_back_weekly {
        add("Fable".into());
    }
    for window in &grant.clears {
        match window.as_str() {
            "seven_day_overage_included" => add(if grant.gives_back_weekly { "Fable".into() } else { "weekly".into() }),
            "five_hour" | "seven_day" | "seven_day_opus" | "seven_day_sonnet" => {
                let name = limit_name(window);
                add(name.strip_suffix(" limit").unwrap_or(&name).to_string())
            }
            _ => {}
        }
    }
    match names.pop() {
        None => "limits".into(),
        Some(last) if names.is_empty() => format!("{last} limit"),
        Some(last) => format!("{} and {last} limits", names.join(", ")),
    }
}

fn date(at: Option<&str>, hours: bool) -> Option<String> {
    parse_ms(at).and_then(|ms| when((ms / 1000.0).floor(), false, hours, true))
}

pub fn fill_of(offer: &Offer) -> Fill {
    let numbered = match (&offer.early_use, offer.wall) {
        (Some(EarlyUse::Numbered { percent_left, limit_name }), false) => Some((*percent_left, limit_name.clone())),
        _ => None,
    };
    Fill {
        kind: Some(offer.kind.name().into()),
        left: Some(offer.resets_left),
        kind_resets: Some(kind_resets(offer.kind, offer.resets_left)),
        date: date(offer.grant.ends_at.as_deref(), false),
        deadline: date(offer.grant.ends_at.as_deref(), true),
        week: date(offer.weekly_resets_at.as_deref(), true),
        limits: Some(limits_text(&offer.grant)),
        returns: offer.kind.returns().map(str::to_string),
        done: Some(offer.kind.done().into()),
        percent: numbered.as_ref().map(|(p, _)| *p),
        limit: numbered.map(|(_, l)| l),
        held: None,
    }
}

pub fn label(offer: &Offer) -> String {
    let copy = copy();
    let text = fill(&copy.label, &fill_of(offer));
    if offer.kind == Kind::Fable && offer.wall && offer.rate_limit_type.as_deref() == Some("seven_day") {
        format!("{text}{SEP}{}", copy.fable_at_weekly_suffix)
    } else {
        text
    }
}

pub fn early_line(offer: &Offer) -> Option<String> {
    if offer.wall {
        return None;
    }
    let copy = copy();
    match offer.early_use.as_ref()? {
        EarlyUse::Numbered { .. } => Some(fill(&copy.early_line, &fill_of(offer))),
        EarlyUse::Unnumbered => Some(fill(&copy.early_no_number_line, &fill_of(offer))),
    }
}

pub fn confirm_text(offer: &Offer) -> [String; 5] {
    let copy = copy();
    let values = fill_of(offer);
    [
        fill(&copy.confirm_title, &values),
        fill(&copy.confirm_body, &values),
        fill(&copy.confirm_detail, &values),
        fill(&copy.confirm_yes, &values),
        fill(&copy.confirm_no, &values),
    ]
}

pub const CLAIMING_TITLE: &str = "Limit reset";
pub const CLAIMING_MESSAGE: &str = "Resetting your limits\u{2026}";
pub const CLAIMING_DETAIL: &str = "This usually takes a few seconds.";
pub const CHECKING: &str = "Checking for a reset\u{2026}";

const NO_RESET: &str = "No reset to use";
const NOT_AT_LIMIT: &str = "you're not at a usage limit right now";
const CANT_FOR_LIMIT: &str = "Your reset can't be used for this limit right now";
const NONE_REFILL: &str = "None of your resets refill your";
const NO_FABLE_USAGE: &str = "no Fable usage this week to give back";
const STILL_AT: &str = "{Kind} used \u{b7} you're still at your {limit} until {date} \u{b7} {kindResets} left";
const NO_LONGER: &str = "Your {kind} is no longer on offer \u{b7} nothing was used";
const CANT_NOW: &str = "Your reset can't be used right now";
const NOT_AT_ONE: &str = "Your reset only works at a usage limit, and you're not at one now \u{b7} nothing was used";
pub const CHECK_FAILED: &str = "Couldn't check for a reset right now \u{b7} try again in a moment";
const ALREADY_USED: &str = "That reset was already used \u{b7} nothing changed just now \u{b7} {kindResets} left";
const NOT_AVAILABLE: &str = "This reset isn't available any more \u{b7} nothing was used";
const LIFTED_ON_ITS_OWN: &str = "Your limit had already reset on its own \u{b7} nothing was used";
const CLEAR: &str = "Your limits are clear";
const ANOTHER_STARTED: &str = "Another reset was just started on your account \u{b7} checking your limits now \u{b7} if you're still at the limit in a minute, try again";
const EARLIER_GOING: &str = "Your earlier reset may still be going through \u{b7} checking your limits now \u{b7} try again in a minute if they aren't refilled";
const ANOTHER_STARTED_UNUSED: &str = "Another reset was just started on your account \u{b7} this one wasn't used \u{b7} try again in a minute";
const EARLIER_WENT: &str = "Your earlier reset went through after all \u{b7} checking your limits now";
const EARLIER_MAYBE: &str = "This reset isn't available any more \u{b7} your earlier try may have gone through \u{b7} checking your limits now";
const SEND_TO_CONTINUE: &str = "send a message to continue";
const BEING_RESET: &str = "Your limits are already being reset \u{b7} one moment";
const BAD_LOGIN: &str = "Couldn't reset your limits with this login \u{b7} run /login, then try again";

fn run_again() -> String {
    format!("run /{COMMAND} again to use one")
}
fn different_offer() -> String {
    format!("A different reset is on offer now \u{b7} nothing was used \u{b7} run /{COMMAND} again to see it")
}
fn may_have_lifted() -> String {
    format!("This limit may have lifted already \u{b7} checking your limits now \u{b7} run /{COMMAND} again in a moment to use your reset anyway")
}
fn saved_for_limit() -> String {
    format!("You have a reset saved for when you reach a usage limit \u{b7} run /{COMMAND} when you do")
}
fn not_while_low_priority() -> String {
    format!("Resets can't be used while you continue at lower priority \u{b7} run /{COMMAND} after that ends")
}
fn doesnt_refill(limit: &str) -> String {
    format!("Your reset doesn't refill your {limit}, so it can't be used until that resets")
}

#[derive(Clone, Debug, PartialEq)]
pub struct Outcome {
    pub outcome: &'static str,
    pub text: String,
}

fn answer(outcome: &'static str, text: impl Into<String>) -> Outcome {
    Outcome { outcome, text: text.into() }
}

#[derive(Clone, Debug, PartialEq)]
struct Wall {
    rate_limit_type: String,
    resets_at: f64,
    epoch: String,
}

#[derive(Clone, Debug)]
enum Phase {
    Idle,
    Asking { wall: Wall },
    Answered { wall: Wall, status: Option<Status>, answered_at: f64, last: bool },
    Failed { wall: Wall, failures: u32 },
}

struct State {
    phase: Phase,
    claiming: bool,
    continuable_wall: Option<f64>,
    unsettled: Option<(String, String, String, f64)>,
    wall_surface: Option<(Wall, String)>,
    unused_answered_for: Option<String>,
    unused_drops: u32,
}

static STATE: Mutex<State> = Mutex::new(State {
    phase: Phase::Idle,
    claiming: false,
    continuable_wall: None,
    unsettled: None,
    wall_surface: None,
    unused_answered_for: None,
    unused_drops: 0,
});

fn with<T>(f: impl FnOnce(&mut State) -> T) -> T {
    f(&mut STATE.lock().unwrap_or_else(|e| e.into_inner()))
}

fn resettable(limits: &Limits) -> bool {
    limits.blocks_until_reset() && limits.rate_limit_type.as_deref().is_some_and(|w| WALL_WINDOWS.contains(&w)) && super::wall_capable()
}

fn wall_of(limits: &Limits) -> Option<Wall> {
    if !resettable(limits) {
        return None;
    }
    Some(Wall { rate_limit_type: limits.rate_limit_type.clone()?, resets_at: limits.resets_at?, epoch: super::account_epoch() })
}

fn same_wall(wall: &Wall, limits: &Limits) -> bool {
    limits.rate_limit_type.as_deref() == Some(wall.rate_limit_type.as_str()) && limits.resets_at == Some(wall.resets_at) && wall.epoch == super::account_epoch()
}

fn answered(limits: &Limits) -> Option<Option<Status>> {
    match with(|s| s.phase.clone()) {
        Phase::Answered { wall, status, .. } if same_wall(&wall, limits) => Some(status),
        _ => None,
    }
}

fn failed(limits: &Limits) -> bool {
    matches!(with(|s| s.phase.clone()), Phase::Failed { wall, .. } if same_wall(&wall, limits))
}

fn cooling_down(status: &Status) -> bool {
    parse_ms(status.cooldown_until.as_deref()).is_some_and(|at| at > super::now_ms())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Asker {
    Wall,
    Command,
    Dialog,
}

fn due(answered_at: f64, last: bool, status: &Option<Status>, limits: &Limits, asker: Asker, now: f64) -> bool {
    if last {
        return false;
    }
    let age = now - answered_at;
    if wall_offers(limits, now).first().is_some() {
        return false;
    }
    let cooldown = status.as_ref().and_then(|s| parse_ms(s.cooldown_until.as_deref()));
    let settled = age < 0.0 || age >= COMMAND_TTL_MS && cooldown.map_or(true, |at| now >= at.min(answered_at + 150_000.0));
    match asker {
        Asker::Wall => age < 0.0 || age >= WALL_TTL_MS,
        Asker::Command => settled,
        Asker::Dialog => settled && (status.is_none() || held_unusable(limits)),
    }
}

fn held_unusable(limits: &Limits) -> bool {
    matches!(answered(limits), Some(Some(status)) if status.eligible && !status.grants.iter().any(|g| g.usable_now) && status.grants.iter().any(|g| g.resets_left > 0))
}

fn wall_enabled() -> bool {
    enabled()
}

pub async fn ask(limits: &Limits, asker: Asker, surface: Option<&str>) {
    if if asker == Asker::Wall { !wall_enabled() } else { !enabled() } {
        return;
    }
    let Some(wall) = wall_of(limits) else { return };
    let now = super::now_ms();
    let mut failures = 0;
    let mut previous = None;
    if let Some(surface) = surface {
        with(|s| s.wall_surface = Some((wall.clone(), surface.to_string())));
    }
    let standing = with(|s| s.phase.clone());
    match &standing {
        Phase::Answered { wall: w, status, answered_at, last } if *w == wall => {
            if !due(*answered_at, *last, status, limits, asker, now) {
                return;
            }
            previous = Some(standing.clone());
        }
        Phase::Asking { wall: w } if *w == wall => return,
        Phase::Failed { wall: w, failures: f } if *w == wall => {
            if asker == Asker::Wall && *f >= MAX_FAILURES {
                return;
            }
            failures = *f;
        }
        _ => {}
    }
    let proceed = with(|s| {
        if matches!(&s.phase, Phase::Asking { wall: w } if *w == wall) {
            return false;
        }
        s.phase = Phase::Asking { wall: wall.clone() };
        true
    });
    if !proceed {
        return;
    }
    let surface = surface
        .map(str::to_string)
        .or_else(|| with(|s| s.wall_surface.clone()).filter(|(w, _)| *w == wall).map(|(_, surface)| surface))
        .unwrap_or_else(|| "cli_menu".into());
    let read = UsageRead::AtWall { surface };
    let outcome = within(ASK_TIMEOUT_MS, read_usage(&read, "cedar-ember")).await.unwrap_or(UsageOutcome::Failed);
    with(|s| {
        if !matches!(&s.phase, Phase::Asking { wall: w } if *w == wall) {
            return;
        }
        let status = match &outcome {
            UsageOutcome::Answered(body) => parse_status(body.get("cedar_ember")),
            _ => None,
        };
        let unavailable = matches!(outcome, UsageOutcome::Failed) || status.as_ref().and_then(|st| st.ineligible_reason.as_deref()) == Some("unavailable");
        let now = super::now_ms();
        s.phase = match (unavailable, previous.clone()) {
            (true, Some(Phase::Answered { wall, status, last, .. })) => Phase::Answered { wall, status, answered_at: now, last },
            (true, _) => Phase::Failed { wall: wall.clone(), failures: failures + 1 },
            (false, _) => {
                let last = matches!(outcome, UsageOutcome::NoProfileScope | UsageOutcome::NotAuthorized);
                Phase::Answered { wall: wall.clone(), status, answered_at: now, last }
            }
        };
    });
}

pub async fn ask_at_wall(limits: &Limits) {
    if !wall_enabled() || !resettable(limits) {
        return;
    }
    with(|s| {
        s.continuable_wall = limits.resets_at;
        if s.unsettled.as_ref().is_some_and(|(_, _, epoch, _)| *epoch != super::account_epoch()) {
            s.unsettled = None;
        }
    });
    ask(limits, Asker::Wall, Some("cli_menu")).await;
}

pub fn wall_offers(limits: &Limits, now_ms: f64) -> Vec<Offer> {
    let Some(Some(status)) = answered(limits) else { return Vec::new() };
    if !resettable(limits)
        || limits.resets_at.map_or(true, |at| at * 1000.0 <= now_ms)
        || super::low_priority::active()
        || !enabled()
    {
        return Vec::new();
    }
    let window = limits.rate_limit_type.clone();
    let total = total_left(&status).max(1);
    groups(&status, window.as_deref(), now_ms)
        .into_iter()
        .filter_map(|group| {
            let (grant, ends) = group.target?;
            Some(Offer {
                wall: true,
                kind: group.kind,
                grant,
                resets_left: group.resets_left.max(1),
                total_resets_left: total,
                weekly_resets_at: status.weekly_resets_at.clone(),
                ends_at_ms: ends,
                rate_limit_type: window.clone(),
                early_use: None,
                at_limit: true,
            })
        })
        .collect()
}

pub fn wall_unusable(limits: &Limits, now_ms: f64) -> Vec<Unusable> {
    match (answered(limits), limits.rate_limit_type.as_deref()) {
        (Some(Some(status)), Some(window)) => unusable(&status, Some(window), now_ms),
        _ => Vec::new(),
    }
}

pub fn spent_line(limits: &Limits, now_ms: f64) -> Option<String> {
    let Some(Some(status)) = answered(limits) else { return None };
    if !resettable(limits)
        || !status.eligible
        || status.grants.is_empty()
        || status.grants.iter().any(|g| g.resets_left > 0 || g.usable_now)
        || limits.resets_at.map_or(true, |at| at * 1000.0 <= now_ms)
        || !enabled()
    {
        return None;
    }
    Some(fill(&copy().spent_line, &Fill { left: Some(0), ..Default::default() }))
}

pub fn claim_in_doubt() -> bool {
    let epoch = super::account_epoch();
    let now = super::now_ms();
    with(|s| s.claiming || s.unsettled.as_ref().is_some_and(|(_, _, e, at)| *e == epoch && now - at < UNSETTLED_MS))
}

fn nothing_now(status: Option<&Status>) -> Outcome {
    let Some(status) = status.filter(|s| s.eligible && !s.grants.is_empty()) else {
        return answer("not_offered", format!("{NO_RESET}{SEP}{NOT_AT_LIMIT}"));
    };
    let live: Vec<&Grant> = status.grants.iter().filter(|g| g.resets_left > 0).collect();
    let values = Fill { left: Some(total_left(status)), date: date(live.first().and_then(|g| g.ends_at.as_deref()), false), ..Default::default() };
    if live.is_empty() {
        return answer("spent", fill(&copy().spent_line, &values));
    }
    let blocked = live.iter().flat_map(|g| g.blocking.iter()).find_map(|w| named_window(w));
    let lead = match blocked {
        Some(limit) => doesnt_refill(&limit),
        None if live.iter().all(|g| g.paused) => format!("{CANT_NOW}{SEP}it is paused"),
        None if cooling_down(status) => format!("{CANT_NOW}{SEP}try again in a minute"),
        None if live.iter().all(|g| g.use_requires_limit) => saved_for_limit(),
        None => format!("{CANT_NOW}{SEP}try again later"),
    };
    answer("not_offered", fill(&format!("{lead}{SEP}{{resets}} left{SEP}use by {{date}}"), &values))
}

fn why_not(limits: &Limits) -> String {
    let (Some(Some(status)), Some(window)) = (answered(limits), limits.rate_limit_type.as_deref()) else { return NO_RESET.into() };
    let live: Vec<&Grant> = status.grants.iter().filter(|g| g.resets_left > 0).collect();
    if live.is_empty() {
        return NO_RESET.into();
    }
    if !live.iter().any(|g| refills(g, window)) {
        return format!("{NONE_REFILL} {}", limit_name(window));
    }
    if window == "seven_day" && live.iter().all(|g| g.gives_back_weekly && g.blocking.iter().any(|w| w == "seven_day")) {
        return format!("Your Fable reset can't be used right now{SEP}{NO_FABLE_USAGE}");
    }
    if let Some(limit) = live.iter().filter(|g| refills(g, window)).flat_map(|g| g.blocking.iter()).find_map(|w| named_window(w)) {
        return doesnt_refill(&limit);
    }
    if live.iter().all(|g| g.paused) {
        return format!("{CANT_FOR_LIMIT}{SEP}it is paused");
    }
    if cooling_down(&status) {
        return format!("{CANT_FOR_LIMIT}{SEP}try again in a minute");
    }
    CANT_FOR_LIMIT.into()
}

fn with_reset(lead: String, limits: &Limits) -> String {
    match limits.blocks_until_reset().then(|| limits.resets_at.and_then(|at| when(at, false, true, false))).flatten() {
        Some(at) => format!("{lead}{SEP}this limit resets {at}"),
        None => format!("{lead}{SEP}{NOT_AT_LIMIT}"),
    }
}

fn nothing_at_wall(limits: &Limits) -> Outcome {
    if let Some(spent) = spent_line(limits, super::now_ms()) {
        return answer("spent", spent);
    }
    if failed(limits) {
        let copy = copy();
        return answer("unavailable", if claim_in_doubt() { fill(&copy.unconfirmed_line, &Fill::default()) } else { CHECK_FAILED.into() });
    }
    if let (Some(Some(status)), Some(window)) = (answered(limits), limits.rate_limit_type.as_deref()) {
        if !status.exhausted.iter().any(|w| w == window) && status.grants.iter().any(|g| g.usable_now && !g.paused && refills(g, window)) {
            return answer("not_offered", may_have_lifted());
        }
    }
    answer("not_offered", with_reset(why_not(limits), limits))
}

fn kinds_text(kinds: &[Kind]) -> String {
    let mut names: Vec<String> = kinds.iter().map(|k| format!("a {}", k.name())).collect();
    match names.pop() {
        None => "nothing here".into(),
        Some(last) if names.is_empty() => last,
        Some(last) => format!("{} or {last}", names.join(", ")),
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Next {
    Confirm(Offer),
    Choose { offers: Vec<Offer>, unusable: Vec<Unusable> },
    Answer(Outcome),
}

fn next(offers: Vec<Offer>, unusable: Vec<Unusable>, kind: Option<Kind>) -> Next {
    let pick = match kind {
        Some(kind) => offers.iter().find(|o| o.kind == kind).cloned(),
        None if offers.len() == 1 => offers.first().cloned(),
        None => None,
    };
    if let Some(offer) = pick {
        return Next::Confirm(offer);
    }
    let Some(kind) = kind else { return Next::Choose { offers, unusable } };
    let kinds: Vec<Kind> = offers.iter().map(|o| o.kind).collect();
    let lead = match unusable.iter().find(|u| u.kind == kind) {
        None => fill(&copy().no_kind_line, &Fill { kind: Some(kind.name().into()), ..Default::default() }),
        Some(u) if u.reason.starts_with("can't be used") => format!("Your {} {}", kind.name(), u.reason),
        Some(u) => format!("Your {} can't be used right now{SEP}{}", kind.name(), u.reason),
    };
    Next::Answer(answer("not_offered", format!("{lead}{SEP}you can use {}", kinds_text(&kinds))))
}

fn anytime_offers(status: &Status, now_ms: f64) -> Vec<Offer> {
    let total = total_left(status).max(1);
    groups(status, None, now_ms)
        .into_iter()
        .filter_map(|group| {
            let (grant, ends) = group.target?;
            let early = early_use(&grant, status);
            Some(Offer {
                wall: false,
                kind: group.kind,
                resets_left: group.resets_left.max(1),
                total_resets_left: total,
                weekly_resets_at: status.weekly_resets_at.clone(),
                ends_at_ms: ends,
                rate_limit_type: None,
                early_use: early,
                at_limit: status.at_limit,
                grant,
            })
        })
        .collect()
}

pub async fn offers_for(asker: Asker, kind: Option<Kind>, api: &ApiClient, model: &str) -> Next {
    if with(|s| s.claiming) {
        return Next::Answer(answer("unavailable", BEING_RESET));
    }
    let limits = crate::quota_state::current();
    if limits.status != "rejected" && super::wall_capable() && enabled() {
        if super::low_priority::active() {
            return Next::Answer(answer("not_offered", not_while_low_priority()));
        }
        let outcome = within(ASK_TIMEOUT_MS, read_usage(&UsageRead::CedarEmber, "cedar-ember")).await.unwrap_or(UsageOutcome::Failed);
        let status = match &outcome {
            UsageOutcome::Answered(body) => parse_status(body.get("cedar_ember")),
            _ => None,
        };
        let unavailable = matches!(outcome, UsageOutcome::Failed) || status.as_ref().and_then(|s| s.ineligible_reason.as_deref()) == Some("unavailable");
        if unavailable {
            let copy = copy();
            return Next::Answer(answer("unavailable", if claim_in_doubt() { fill(&copy.unconfirmed_anytime_line, &Fill::default()) } else { CHECK_FAILED.into() }));
        }
        settle_unsettled(status.as_ref(), api, model).await;
        let Some(status) = status else { return Next::Answer(nothing_now(None)) };
        let now = super::now_ms();
        let offers = anytime_offers(&status, now);
        if offers.is_empty() {
            return Next::Answer(nothing_now(Some(&status)));
        }
        return next(offers, unusable(&status, None, now), kind);
    }
    let pending = with(|s| matches!(s.phase, Phase::Asking { .. }));
    ask(&limits, asker, None).await;
    if pending && failed(&crate::quota_state::current()) {
        ask(&crate::quota_state::current(), asker, None).await;
    }
    let limits = crate::quota_state::current();
    let offers = wall_offers(&limits, super::now_ms());
    if offers.is_empty() {
        if let Some(Some(status)) = answered(&limits) {
            let window = limits.rate_limit_type.as_deref().unwrap_or_default();
            if cooling_down(&status) || !status.exhausted.iter().any(|w| w == window) && status.grants.iter().any(|g| g.usable_now && !g.paused && refills(g, window)) {
                recheck(api, model).await;
            }
        }
        return Next::Answer(nothing_at_wall(&limits));
    }
    next(offers, wall_unusable(&limits, super::now_ms()), kind)
}

async fn recheck(api: &ApiClient, model: &str) {
    if crate::auto_resume::armed() {
        crate::auto_resume::recheck(api, model).await;
    } else {
        crate::quota::probe(api, model).await;
    }
}

async fn settle_unsettled(status: Option<&Status>, api: &ApiClient, model: &str) {
    let epoch = super::account_epoch();
    let Some((grant, _, e, _)) = with(|s| s.unsettled.clone()) else { return };
    if e != epoch {
        with(|s| s.unsettled = None);
        return;
    }
    if status.is_some_and(|s| s.grants.iter().any(|g| g.id == grant && g.usable_now)) {
        return;
    }
    recheck(api, model).await;
    if status.is_some_and(|s| !cooling_down(s)) {
        with(|s| s.unsettled = None);
    }
}

pub fn kept(offer: &Offer) -> Outcome {
    let copy = copy();
    let template = if offer.grant.use_requires_limit { copy.kept_line } else { copy.kept_anytime_line };
    answer("kept", fill(&template, &fill_of(offer)))
}

pub fn kept_all(offers: &[Offer]) -> Outcome {
    let Some(first) = offers.first() else { return answer("kept", NO_RESET) };
    let soonest = offers.iter().fold(first, |best, o| match (o.ends_at_ms, best.ends_at_ms) {
        (Some(_), None) => o,
        (Some(at), Some(b)) if at < b => o,
        _ => best,
    });
    answer("kept", fill(&copy().kept_choice_line, &fill_of(soonest)))
}

#[derive(Clone, Debug, PartialEq)]
struct Claimed {
    result: String,
    reason: Option<String>,
    resets_left: Option<i64>,
    cleared: Vec<String>,
    weekly_resets_at: Option<String>,
}

async fn claim(grant: &str, request_id: &str) -> Claimed {
    let failed = |result: &str| Claimed { result: result.into(), reason: None, resets_left: None, cleared: Vec::new(), weekly_resets_at: None };
    if super::organization_uuid().is_none() {
        super::debug("[cedar-ember] no OAuth organization; cannot claim");
        return failed("auth_error");
    }
    if !grant_id(grant) || !token_id(request_id) {
        return failed("error");
    }
    let body = json!({ "program": PROGRAM, "grant_id": grant, "request_id": request_id });
    let answer = match reset_rate_limits(body, CLAIM_TIMEOUT_MS).await {
        Ok(answer) => answer,
        Err(super::CallError::NoAuth(detail)) => {
            super::warn(&format!("[cedar-ember] claim not sent: {detail}"));
            return failed("auth_error");
        }
        Err(super::CallError::Failed) => return failed("error"),
    };
    match answer.status {
        429 => return failed("rate_limited"),
        401 | 403 => return failed("auth_error"),
        s if !(200..300).contains(&s) => return failed("error"),
        _ => {}
    }
    let Some(body) = answer.body.filter(Value::is_object) else {
        crate::error_ring::remember_message("[cedar-ember] unreadable claim response");
        super::warn("[cedar-ember] unreadable claim response");
        return failed("error");
    };
    let results = ["reset", "already_used", "not_limited", "cooldown", "ineligible", "unavailable"];
    Claimed {
        result: one_of(body.get("result"), &results, "unavailable"),
        reason: body.get("reason").and_then(Value::as_str).map(str::to_string),
        resets_left: super::whole(&body, "resets_left"),
        cleared: windows(body.get("cleared")),
        weekly_resets_at: body.get("weekly_resets_at").and_then(Value::as_str).map(str::to_string),
    }
}

fn tracked(cleared: &[String]) -> Vec<String> {
    cleared.iter().filter(|w| WALL_WINDOWS.contains(&w.as_str())).cloned().collect()
}

fn lift(cleared: &[String]) {
    let mut limits = crate::quota_state::current();
    if limits.status != "rejected" || !limits.rate_limit_type.as_ref().is_some_and(|w| cleared.contains(w)) {
        return;
    }
    limits.status = "allowed".into();
    limits.rate_limit_type = None;
    limits.resets_at = None;
    crate::quota_state::set(limits);
}

fn after_reset(cleared: &[String], continues: bool) {
    crate::auto_resume::cancel(crate::auto_resume::Cancel::CedarEmber);
    super::low_priority::end(super::low_priority::End::Reset, super::now_ms());
    lift(cleared);
    with(|s| s.phase = Phase::Idle);
    if continues {
        crate::auto_resume::queue_auto_continue();
    }
}

fn continues_at(wall_resets_at: f64) -> bool {
    with(|s| {
        let yes = auto_continue() && s.continuable_wall == Some(wall_resets_at);
        s.continuable_wall = None;
        yes
    })
}

pub async fn use_reset(offer: &Offer, api: &ApiClient, model: &str) -> Outcome {
    if with(|s| std::mem::replace(&mut s.claiming, true)) {
        return answer("unavailable", BEING_RESET);
    }
    let limits = crate::quota_state::current();
    let result = within(CLAIM_DEADLINE_MS + ASK_TIMEOUT_MS, claim_offer(offer, &limits, api, model)).await;
    with(|s| s.claiming = false);
    result.unwrap_or_else(|| {
        let copy = copy();
        answer("unavailable", fill(if offer.wall { &copy.unconfirmed_line } else { &copy.unconfirmed_anytime_line }, &fill_of(offer)))
    })
}

fn request_id_for(grant: &str) -> (bool, String) {
    let epoch = super::account_epoch();
    let now = super::now_ms();
    with(|s| match &s.unsettled {
        Some((g, request, e, at)) if g == grant && *e == epoch && now - at < UNSETTLED_MS => (true, request.clone()),
        _ => (false, uuid::Uuid::new_v4().to_string()),
    })
}

fn remember_unsettled(grant: &str, request: &str) {
    let epoch = super::account_epoch();
    let now = super::now_ms();
    with(|s| {
        let at = match &s.unsettled {
            Some((_, r, _, at)) if r == request => *at,
            _ => now,
        };
        s.unsettled = Some((grant.to_string(), request.to_string(), epoch, at));
    });
}

async fn claim_offer(offer: &Offer, limits: &Limits, api: &ApiClient, model: &str) -> Outcome {
    let copy = copy();
    let wall = if offer.wall || wall_of(limits).is_some() { wall_of(limits) } else { None };
    let mut target = offer.clone();
    if offer.wall || wall.is_some() {
        ask(limits, Asker::Command, None).await;
        let limits = crate::quota_state::current();
        let offers = wall_offers(&limits, super::now_ms());
        if wall_of(&limits).is_none() || offers.is_empty() {
            return nothing_at_wall(&limits);
        }
        let Some(current) = offers.iter().find(|o| o.kind == offer.kind) else {
            let kinds: Vec<Kind> = offers.iter().map(|o| o.kind).collect();
            return answer(
                "not_offered",
                format!("{}{SEP}you can use {}", fill(NO_LONGER, &Fill { kind: Some(offer.kind.name().into()), ..Default::default() }), kinds_text(&kinds)),
            );
        };
        if current.grant.id != offer.grant.id {
            return answer("not_offered", different_offer());
        }
        target = current.clone();
    }
    let (retrying, request) = request_id_for(&target.grant.id);
    let claimed = within(CLAIM_DEADLINE_MS, claim(&target.grant.id, &request)).await.unwrap_or(Claimed {
        result: "error".into(),
        reason: None,
        resets_left: None,
        cleared: Vec::new(),
        weekly_resets_at: None,
    });
    let others = target.resets_left - target.grant.resets_left;
    let left = claimed.resets_left.unwrap_or(if claimed.result == "already_used" { 0 } else { (target.grant.resets_left - 1).max(0) });
    let mut values = fill_of(&target);
    values.left = Some(others + left);
    values.kind_resets = Some(kind_resets(target.kind, others + left));
    values.week = date(claimed.weekly_resets_at.as_deref().or(target.weekly_resets_at.as_deref()), true);
    let cleared = tracked(&claimed.cleared);
    match claimed.result.as_str() {
        "reset" => {
            with(|s| s.unsettled = None);
            drop_unused_cache();
            match &wall {
                Some(wall) => {
                    let mut lifted = vec![wall.rate_limit_type.clone()];
                    lifted.extend(cleared.iter().filter(|w| **w != wall.rate_limit_type).cloned());
                    if !clears(&target.grant, &wall.rate_limit_type) {
                        let before = crate::quota_state::generation();
                        let _ = within(ASK_TIMEOUT_MS, crate::quota::probe(api, model)).await;
                        let read = crate::quota_state::generation() > before;
                        let now = crate::quota_state::current();
                        if read && now.blocks_until_reset() && now.rate_limit_type.as_deref() == Some(wall.rate_limit_type.as_str()) {
                            with(|s| s.phase = Phase::Idle);
                            let mut still = values.clone();
                            still.limit = Some(limit_name(&wall.rate_limit_type));
                            still.date = now.resets_at.and_then(|at| when(at, false, true, true));
                            return answer("reset", fill(STILL_AT, &still));
                        }
                        if read {
                            lifted.clear();
                        }
                    }
                    let continues = continues_at(wall.resets_at);
                    after_reset(&lifted, continues);
                    let text = fill(&copy.success_line, &values);
                    answer("reset", if continues { text } else { format!("{text}{SEP}{SEND_TO_CONTINUE}") })
                }
                None => {
                    lift(&cleared);
                    recheck(api, model).await;
                    answer("reset", fill(&copy.success_line, &values))
                }
            }
        }
        "not_limited" => {
            with(|s| s.unsettled = None);
            match &wall {
                Some(wall) => {
                    let continues = continues_at(wall.resets_at);
                    after_reset(&[wall.rate_limit_type.clone()], continues);
                    let text = if retrying { CLEAR } else { LIFTED_ON_ITS_OWN };
                    answer("reset", if continues { text.to_string() } else { format!("{text}{SEP}{SEND_TO_CONTINUE}") })
                }
                None if retrying => {
                    recheck(api, model).await;
                    answer("not_offered", EARLIER_MAYBE)
                }
                None => answer("not_offered", NOT_AT_ONE),
            }
        }
        "cooldown" => {
            if !retrying {
                with(|s| s.unsettled = None);
            }
            recheck(api, model).await;
            answer("unavailable", if retrying { EARLIER_GOING } else if wall.is_some() { ANOTHER_STARTED } else { ANOTHER_STARTED_UNUSED })
        }
        "already_used" => {
            if retrying {
                with(|s| {
                    s.unsettled = None;
                    s.phase = Phase::Idle;
                });
                recheck(api, model).await;
                return answer("spent", EARLIER_WENT);
            }
            if target.total_resets_left - target.grant.resets_left > 0 {
                with(|s| s.phase = Phase::Idle);
                recheck(api, model).await;
                return answer("spent", fill(&format!("{ALREADY_USED}{SEP}{}", run_again()), &values));
            }
            recheck(api, model).await;
            answer("spent", fill(ALREADY_USED, &values))
        }
        "ineligible" => {
            with(|s| s.phase = Phase::Idle);
            if retrying {
                with(|s| s.unsettled = None);
                recheck(api, model).await;
                return answer("not_offered", EARLIER_MAYBE);
            }
            if wall.is_some() {
                answer("not_offered", with_reset(NOT_AVAILABLE.into(), limits))
            } else {
                answer("not_offered", NOT_AVAILABLE)
            }
        }
        "auth_error" => answer("unavailable", BAD_LOGIN),
        "rate_limited" => answer(
            "unavailable",
            fill(if retrying { if wall.is_some() { &copy.unconfirmed_line } else { &copy.unconfirmed_anytime_line } } else { &copy.unavailable_line }, &values),
        ),
        _ => {
            remember_unsettled(&target.grant.id, &request);
            if !cleared.is_empty() {
                lift(&cleared);
            }
            with(|s| s.phase = Phase::Idle);
            recheck(api, model).await;
            let template = if retrying {
                &copy.still_unconfirmed_line
            } else if wall.is_some() {
                &copy.unconfirmed_line
            } else {
                &copy.unconfirmed_anytime_line
            };
            answer("unavailable", fill(template, &values))
        }
    }
}

pub fn parse_kind(arg: &str) -> Result<Option<Kind>, ()> {
    let text = arg.trim().to_lowercase();
    match text.as_str() {
        "" => Ok(None),
        "5-hour" | "5h" | "five-hour" => Ok(Some(Kind::Session)),
        other => KINDS.iter().copied().find(|k| k.id() == other).map(Some).ok_or(()),
    }
}

pub fn bad_name() -> String {
    format!("That isn't a reset name \u{b7} try /{COMMAND} fable, full, 5-hour or weekly, or just /{COMMAND} to see the resets you have")
}

pub fn five_hour_hint() -> String {
    format!("or run just /{COMMAND} to reset your 5-hour limit now (uses your weekly limit)")
}

fn unresettable(limits: &Limits, now_ms: f64) -> Option<String> {
    let window = limits.rate_limit_type.as_deref()?;
    (limits.status == "rejected"
        && window != "five_hour"
        && WALL_WINDOWS.contains(&window)
        && limits.resets_at.map_or(true, |at| at * 1000.0 > now_ms))
    .then(|| window.to_string())
}

pub async fn command(arg: &str, api: &ApiClient, model: &str) -> Next {
    let limits = crate::quota_state::current();
    if !enabled() {
        if let Some(window) = unresettable(&limits, super::now_ms()) {
            let where_ = if super::hosted() { "see Usage in Settings for any resets you have" } else { "any resets you have are at https://claude.ai/settings/usage" };
            return Next::Answer(answer("not_offered", format!("Claude Code can't reset your {}{SEP}{where_}", limit_name(&window))));
        }
        return Next::Answer(super::juniper_tide::use_reset(Asker::Command).await);
    }
    let kind = match parse_kind(arg) {
        Ok(kind) => kind,
        Err(()) => return Next::Answer(answer("not_offered", bad_name())),
    };
    let next = offers_for(Asker::Command, kind, api, model).await;
    let Next::Answer(result) = next else { return next };
    let limits = crate::quota_state::current();
    if !(kind.is_none() && super::juniper_tide::enabled() && wall_offers(&limits, super::now_ms()).is_empty() && !claim_in_doubt()) {
        let hint = kind.is_some() && result.outcome == "not_offered" && super::juniper_tide::enabled() && super::juniper_tide::offered(&limits, super::now_ms());
        return Next::Answer(if hint { answer(result.outcome, format!("{}{SEP}{}", result.text, five_hour_hint())) } else { result });
    }
    let tide = super::juniper_tide::use_reset(Asker::Command).await;
    Next::Answer(if tide.outcome == "not_offered" { result } else { tide })
}

pub fn holds_unused_reset(now_ms: f64) -> bool {
    let Some(account) = super::account_uuid() else { return false };
    let root = crate::config::read_global_root();
    let Some(cache) = root.get("unusedLimitResetStatusCache") else { return false };
    let num = |key: &str| cache.get(key).and_then(Value::as_f64);
    let (Some(checked), Some(valid)) = (num("checkedAt"), num("validUntil")) else { return false };
    crate::transcript::entrypoint() == "cli"
        && cache.get("accountUuid").and_then(Value::as_str) == Some(account.as_str())
        && cache.get("holdsUnusedReset") == Some(&Value::Bool(true))
        && checked <= now_ms
        && now_ms - checked < UNUSED_CACHE_MS
        && now_ms < valid
        && super::claude_ai_login()
        && promo_capable()
}

fn promo_capable() -> bool {
    !super::essential_traffic() && super::first_party() && super::subscriber() && crate::policy_limits::allowed("allow_promo_offers")
}

fn drop_unused_cache() {
    with(|s| {
        s.unused_answered_for = None;
        s.unused_drops += 1;
    });
    let _ = crate::config::transact_global(|root| {
        if let Some(map) = root.as_object_mut() {
            map.remove("unusedLimitResetStatusCache");
        }
        Ok(())
    });
}

fn last_expiry(status: Option<&Status>, now_ms: f64) -> Option<f64> {
    let status = status.filter(|s| s.eligible)?;
    status
        .grants
        .iter()
        .filter(|g| g.resets_left > 0 && !g.paused)
        .map(|g| parse_ms(g.ends_at.as_deref()).unwrap_or(f64::INFINITY))
        .filter(|at| *at > now_ms)
        .fold(None, |best: Option<f64>, at| Some(best.map_or(at, |b| b.max(at))))
}

pub async fn refresh_unused_reset() {
    let Some(account) = super::account_uuid() else { return };
    let key = format!("{}:{account}", super::account_epoch());
    let (answered_for, drops) = with(|s| (s.unused_answered_for.clone(), s.unused_drops));
    if answered_for.as_deref() == Some(key.as_str()) || crate::transcript::entrypoint() != "cli" || !super::claude_ai_login() || !super::wall_capable() || !promo_capable() {
        return;
    }
    let outcome = within(ASK_TIMEOUT_MS, read_usage(&UsageRead::CedarEmber, "cedar-ember")).await;
    if super::account_uuid().as_deref() != Some(account.as_str()) || with(|s| s.unused_drops) != drops || !super::claude_ai_login() || !promo_capable() {
        return;
    }
    let status = match outcome {
        Some(UsageOutcome::NotAuthorized | UsageOutcome::NoProfileScope) => {
            with(|s| s.unused_answered_for = Some(key));
            return;
        }
        Some(UsageOutcome::Answered(body)) => parse_status(body.get("cedar_ember")),
        _ => return,
    };
    if status.as_ref().and_then(|s| s.ineligible_reason.as_deref()) == Some("unavailable") {
        return;
    }
    with(|s| s.unused_answered_for = Some(key));
    let now = super::now_ms();
    let expiry = last_expiry(status.as_ref(), now);
    let valid = (now + UNUSED_CACHE_MS).min(expiry.unwrap_or(f64::INFINITY));
    let _ = crate::config::transact_global(|root| {
        if let Some(map) = root.as_object_mut() {
            map.insert(
                "unusedLimitResetStatusCache".into(),
                json!({ "accountUuid": account, "holdsUnusedReset": expiry.is_some(), "checkedAt": now, "validUntil": valid }),
            );
        }
        Ok(())
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn grant(clears: &[&str]) -> Grant {
        parse_grant(&json!({"id": "g1", "resets_left": 1, "clears": clears, "usable_now": true})).unwrap()
    }

    #[test]
    fn kinds_follow_clears() {
        assert_eq!(kind_of(&grant(&["five_hour"])), Kind::Session);
        assert_eq!(kind_of(&grant(&["seven_day"])), Kind::Weekly);
        assert_eq!(kind_of(&grant(&["five_hour", "seven_day"])), Kind::Full);
    }

    #[test]
    fn kind_names_and_counts() {
        assert_eq!(kind_resets(Kind::Session, 2), "2 five-hour resets");
        assert_eq!(kind_resets(Kind::Weekly, 0), "no weekly resets");
        assert_eq!(held_text(&[(Kind::Weekly, 1), (Kind::Session, 2)]), "1 weekly, 2 five-hour resets");
        assert_eq!(parse_kind("5h"), Ok(Some(Kind::Session)));
        assert_eq!(parse_kind("bogus"), Err(()));
    }
}
