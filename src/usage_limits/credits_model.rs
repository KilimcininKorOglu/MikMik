use serde_json::Value;

use super::plan;

const ASK_GATE: &str = "tengu_jazzy_corbato";
const BILLING_GATE: &str = "tengu_saffron_lattice";
pub const CREDITS_READY: &str = "credits_ready";
const SEE_SETTINGS: &str = "See Settings\u{a0}\u{2192}\u{a0}Usage.";

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Credits {
    pub overages_enabled: bool,
    pub blocked: bool,
    pub balance: Option<f64>,
}

pub fn usable(credits: &Credits) -> bool {
    credits.overages_enabled && !credits.blocked && credits.balance.map_or(true, |amount| amount > 0.0)
}

pub fn display(model: &str) -> String {
    crate::model::display(model).unwrap_or_else(|| model.to_string())
}

fn family(name: &str) -> &str {
    name.split(' ').next().unwrap_or(name)
}

fn versioned_family(name: &str) -> bool {
    ["Fable", "Haiku", "Mythos", "Opus", "Sonnet"].iter().any(|family| {
        name == *family
            || name.strip_prefix(family).and_then(|rest| rest.strip_prefix(' ')).is_some_and(|version| {
                !version.is_empty() && version == version.trim() && version.parse::<f64>().is_ok_and(f64::is_finite)
            })
    })
}

fn ended_on() -> Option<Option<String>> {
    let config = match crate::config::growthbook_feature(BILLING_GATE) {
        Some(Value::Object(map)) => map,
        _ => serde_json::Map::new(),
    };
    match config.get("endedOn") {
        Some(Value::Bool(false)) | Some(Value::Null) => Some(None),
        Some(Value::String(text)) => {
            let valid = text.len() == 10
                && (text.starts_with("2026-") || text.starts_with("2027-"))
                && chrono::NaiveDate::parse_from_str(text, "%Y-%m-%d").is_ok_and(|date| date.format("%Y-%m-%d").to_string() == *text);
            valid.then(|| Some(text.clone()))
        }
        _ => None,
    }
}

fn runs_on(model: &str, on: bool, audience: &str) -> String {
    if !model.starts_with("Fable") {
        return if audience == "seat" {
            let name = if versioned_family(model) { family(model) } else { model };
            format!("{name} runs on usage credits, purchased separately from your plan.")
        } else {
            format!("{model} {} usage credits.", if on { "runs on your" } else { "requires" })
        };
    }
    let verb = if on { "runs on your" } else { "requires" };
    match ended_on() {
        Some(None) => format!("{model} {} usage credits.", if on { "runs on" } else { "requires" }),
        found => {
            let until = found.flatten().and_then(|date| chrono::NaiveDate::parse_from_str(&date, "%Y-%m-%d").ok()).map(|date| date.format("%B %-d").to_string());
            let included = match audience {
                "seat" => "standard seats",
                "plan" => "Pro",
                _ => "your plan",
            };
            let period = until.map_or_else(|| "for a limited time".to_string(), |date| format!("as a promotion until {date}"));
            format!("Fable was included in {included} {period}, and now {verb} usage credits.")
        }
    }
}

fn capped() -> bool {
    let reason = crate::config::read_global_root().get("cachedExtraUsageDisabledReason").and_then(Value::as_str).map(str::to_string);
    matches!(reason.as_deref(), Some("org_level_disabled_until" | "org_spend_cap_reached"))
}

fn manages() -> bool {
    crate::usage_credits::manages_own_credits(plan().as_deref())
}

pub fn declined(model: &str, credits: &Credits) -> String {
    if !manages() {
        return format!("{model} needs usage credits, which your admin manages");
    }
    if matches!(plan().as_deref(), Some("team" | "enterprise")) {
        let state = if credits.overages_enabled { "your organization has used up" } else { "are off for your organization" };
        return format!("{model} needs usage credits, which {state}");
    }
    if !credits.overages_enabled {
        return format!("{model} needs usage credits. See Usage in Settings");
    }
    if capped() { "You've hit your monthly spend limit. See Usage in Settings".into() } else { "You're out of usage credits. See Usage in Settings".into() }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    On,
    Off,
    Capped,
    Empty,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Seat {
    Owner,
    Admin,
    Member,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Rich {
    pub title: String,
    pub body: String,
    pub state: State,
    pub seat: Seat,
}

fn body(model: &str, seat: Seat, state: State) -> String {
    let audience = if seat == Seat::Owner { "plan" } else { "seat" };
    if state == State::On {
        return runs_on(model, true, audience);
    }
    if seat == Seat::Member {
        return format!("{model} requires usage credits. Switch models to continue.");
    }
    let tail = match (seat, state) {
        (Seat::Owner, State::Empty) => " You\u{2019}re out of usage credits.",
        (Seat::Owner, State::Capped) => " You\u{2019}ve hit your monthly spend limit.",
        (Seat::Admin, State::Empty) => " Your organization is out of usage credits.",
        _ => "",
    };
    format!("{}{tail}", runs_on(model, false, audience))
}

pub fn rich(model: &str, usable: bool, credits: &Credits) -> Rich {
    let state = if usable {
        State::On
    } else if !credits.overages_enabled {
        State::Off
    } else if capped() {
        State::Capped
    } else {
        State::Empty
    };
    let seat = if plan().as_deref() != Some("team") {
        Seat::Owner
    } else if manages() {
        Seat::Admin
    } else {
        Seat::Member
    };
    Rich { title: format!("{} now runs on usage credits", family(model)), body: body(model, seat, state), state, seat }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Choice {
    pub value: &'static str,
    pub label: String,
    pub description: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Question {
    pub header: &'static str,
    pub question: String,
    pub choices: Vec<Choice>,
    pub rich: Option<Rich>,
}

pub fn question(model: &str, fallback: Option<&str>, fable_weekly_limit: bool, credits: &Credits, rich_client: bool) -> Option<Question> {
    let fallback = fallback?;
    let on = crate::config::growthbook_feature(ASK_GATE).map_or(true, |value| value != Value::Bool(false));
    if !on {
        return None;
    }
    let name = display(model);
    let usable = usable(credits);
    let rich = rich_client.then(|| self::rich(&name, usable, credits));
    let question = if fable_weekly_limit {
        "You've reached your Fable limit for this week. Switch models?".to_string()
    } else {
        format!("{name} now runs on usage credits. Switch models?")
    };
    let second = if usable {
        Choice { value: "consent", label: "Continue with usage credits".into(), description: format!("Stay on {name} for this session") }
    } else {
        let description = match &rich {
            None => declined(&name, credits),
            Some(rich) if rich.seat == Seat::Owner => format!("{} {SEE_SETTINGS}", rich.body),
            Some(rich) => rich.body.clone(),
        };
        Choice { value: "cancelled", label: "Not now".into(), description }
    };
    Some(Question {
        header: "Credits",
        question,
        choices: vec![
            Choice { value: "switch_default", label: format!("Switch to {}", display(fallback)), description: "For this session".into() },
            second,
        ],
        rich,
    })
}

pub fn consent_note(model: &str) -> String {
    format!("If you continue, {} will use credits without asking again.", family(&display(model)))
}

pub fn no_fallback(model: &str) -> (String, &'static str) {
    if crate::env_registry::env_bool("CLAUDE_CODE_NO_MODEL_FALLBACK") {
        (
            "CLAUDE_CODE_NO_MODEL_FALLBACK is set: model substitution is disabled \u{b7} unset it to allow the swap".into(),
            "model_substitution_disabled",
        )
    } else {
        (format!("Your model policy only allows {}, which requires usage credits \u{b7} /model to set it up", display(model)), "no_allowed_fallback")
    }
}

pub fn auto_mode_refuses(fallback: &str, model: &str) -> String {
    format!("Auto mode doesn't run on {}, and {} requires usage credits \u{b7} /model to pick another model", display(fallback), display(model))
}

pub fn auto_mode_policy(adopted: &str, turn_model: &str) -> String {
    format!("Auto mode doesn't run on {}, and the model policy no longer allows {} \u{b7} /model to pick another model", display(adopted), display(turn_model))
}

pub fn switched(fallback: &str, model: &str, persisted: bool) -> String {
    format!(
        "Switched to {}{} \u{b7} {} requires usage credits \u{b7} /model to change",
        display(fallback),
        if persisted { ", now your default model" } else { " for this session" },
        display(model)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn declined_names_who_manages_credits() {
        let credits = Credits { overages_enabled: false, blocked: false, balance: None };
        assert!(!usable(&credits));
        assert!(usable(&Credits { overages_enabled: true, blocked: false, balance: None }));
        assert!(!usable(&Credits { overages_enabled: true, blocked: false, balance: Some(0.0) }));
    }

    #[test]
    fn non_fable_models_run_on_credits() {
        assert_eq!(runs_on("Opus 5", false, "plan"), "Opus 5 requires usage credits.");
        assert_eq!(runs_on("Opus 5", true, "seat"), "Opus runs on usage credits, purchased separately from your plan.");
    }
}
