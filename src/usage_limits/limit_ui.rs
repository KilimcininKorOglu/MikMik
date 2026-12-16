use serde_json::Value;

use super::{plan, tier, truncate};

pub const AUTO_CONTINUE_PROMPT: &str = "You can continue now. Continue the task you were working on when the usage limit was reached; do not repeat work that is already complete.";

pub fn is_auto_continue_prompt(text: &str) -> bool {
    text == AUTO_CONTINUE_PROMPT
}

const COPY_GATE: &str = "tengu_functional_llama";
const UPSELL_GATE: &str = "tengu_tingly_anchor";
const WIDTH: usize = 120;
const SERVED_MAX: usize = 200;

pub const LIMIT_REACHED: &str = "Usage limit reached";
pub const LOGIN_CHANGED: &str = "Automatic continue stopped \u{b7} your login changed or ended \u{b7} send a prompt to continue";
pub const WORKFLOW_HELD: &str =
    "Workflow paused \u{b7} your login changed or ended \u{b7} a prompt continues it on the current login \u{b7} /workflows to stop it";
pub const CAP_NOTIFICATION_KEY: &str = "quota-auto-resume-cap";
pub const CANCELLED_NOTIFICATION_KEY: &str = "quota-auto-resume-cancelled";
pub const CAP_NOTIFICATION: &str = "Automatic continue stopped after repeated usage-limit hits \u{b7} /rate-limit-options to try again";
pub const TICK_MS: f64 = 30_000.0;

#[derive(Clone, Debug, PartialEq)]
pub struct WaitCopy {
    pub waiting: String,
    pub started: String,
    pub rearmed: String,
    pub credits: String,
}

const DEFAULT_WAITING: &str = "Continuing automatically {when} \u{b7} Esc to cancel";
const DEFAULT_STARTED: &str = "Usage limit reached \u{b7} set to continue automatically {when}";
const DEFAULT_REARMED: &str = "Usage limit reached again \u{b7} set to continue automatically {when}";
const DEFAULT_CREDITS: &str = "/usage-credits to continue now";

pub(crate) fn served(value: Option<&Value>) -> Option<String> {
    let text = value?.as_str()?;
    let cleaned: String = text
        .chars()
        .map(|c| {
            let format = matches!(c, '\u{00ad}' | '\u{0600}'..='\u{0605}' | '\u{061c}' | '\u{06dd}' | '\u{070f}' | '\u{180e}'
                | '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2028}' | '\u{2029}' | '\u{2060}'..='\u{2064}'
                | '\u{2066}'..='\u{206f}' | '\u{fe00}'..='\u{fe0f}' | '\u{feff}' | '\u{fff9}'..='\u{fffb}');
            if format { ' ' } else { c }
        })
        .collect();
    let folded = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    (!folded.is_empty()).then(|| truncate(&folded, SERVED_MAX))
}

fn pick(key: &str, value: Option<&Value>, fallback: &str) -> String {
    match served(value) {
        None => fallback.to_string(),
        Some(text) if key == "credits" => truncate(&text, WIDTH),
        Some(text) if text.contains("{when}") => text,
        Some(_) => fallback.to_string(),
    }
}

pub fn copy() -> WaitCopy {
    let config = match crate::config::growthbook_feature(COPY_GATE) {
        Some(Value::Object(map)) => map,
        _ => serde_json::Map::new(),
    };
    WaitCopy {
        waiting: pick("waiting", config.get("waiting"), DEFAULT_WAITING),
        started: pick("started", config.get("started"), DEFAULT_STARTED),
        rearmed: pick("rearmed", config.get("rearmed"), DEFAULT_REARMED),
        credits: pick("credits", config.get("credits"), DEFAULT_CREDITS),
    }
}

fn with_when(template: &str, when: &str) -> String {
    truncate(&template.replacen("{when}", when, 1), WIDTH)
}

pub fn when_phrase(resets_at: Option<f64>, now_ms: f64) -> String {
    match resets_at.filter(|at| at * 1000.0 > now_ms).and_then(|at| crate::quota_state::reset_time(at, false, true, false)) {
        Some(at) => format!("at {at}"),
        None => "shortly".into(),
    }
}

pub fn started_line(resets_at: Option<f64>, now_ms: f64) -> String {
    with_when(&copy().started, &when_phrase(resets_at, now_ms))
}

pub fn rearmed_line(resets_at: Option<f64>, now_ms: f64) -> String {
    with_when(&copy().rearmed, &when_phrase(resets_at, now_ms))
}

pub fn status_line(resets_at: f64) -> String {
    match crate::quota_state::reset_time(resets_at, false, true, false) {
        Some(at) => format!("{LIMIT_REACHED} \u{b7} limit resets {at}"),
        None => LIMIT_REACHED.into(),
    }
}

pub fn footer(stale: bool, armed_resets_at: Option<f64>, reset_passed: bool) -> Option<(String, String)> {
    if stale {
        return Some(("Your usage limit has reset".into(), "Press enter to continue".into()));
    }
    let resets_at = armed_resets_at?;
    let status = status_line(resets_at);
    if reset_passed {
        return Some((status, "Continuing shortly \u{b7} Esc to cancel".into()));
    }
    let at = crate::quota_state::reset_time(resets_at, false, true, false);
    let mut next = with_when(&copy().waiting, &at.map_or_else(|| "when it resets".to_string(), |at| format!("at {at}")));
    let prefix = format!("{LIMIT_REACHED} \u{b7} ");
    if let Some(rest) = next.strip_prefix(&prefix) {
        let mut chars = rest.chars();
        next = chars.next().map(|c| c.to_uppercase().collect::<String>() + chars.as_str()).unwrap_or_default();
    }
    Some((status, next))
}

pub fn credits_row(armed: bool, reset_passed: bool, credits_path: bool, offer_suffix: Option<&str>) -> Option<String> {
    (armed && !reset_passed && credits_path).then(|| match offer_suffix {
        Some(suffix) => format!("{} \u{b7} {suffix}", copy().credits),
        None => copy().credits,
    })
}

pub fn plan_nudge(window: Option<&str>) -> Option<String> {
    let plan = plan();
    let extra = crate::config::global_oauth_account()
        .and_then(|account| account.get("hasExtraUsageEnabled").and_then(Value::as_bool))
        .unwrap_or(false);
    let credits = crate::usage_credits::enabled();
    let manages = matches!(plan.as_deref(), Some("max" | "pro"));
    match plan.as_deref() {
        Some("team" | "enterprise") => {
            if !extra && credits {
                return Some(if manages {
                    "Run /usage-credits to turn on usage credits for your org".into()
                } else {
                    "Run /usage-credits to ask your admin for more".into()
                });
            }
            if extra && window == Some("overage") {
                if credits {
                    return Some(if manages { "Run /usage-credits to raise the cap".into() } else { "Run /usage-credits to ask your admin for more".into() });
                }
                return Some(if manages {
                    "Raise the cap at https://claude.ai/admin-settings/usage".into()
                } else {
                    "Ask your admin for more".into()
                });
            }
            None
        }
        Some("max") if tier().as_deref() == Some("default_claude_max_20x") => {
            (!extra && credits).then(|| "/usage-credits to keep using Claude Code".into())
        }
        Some("pro" | "max") if window == Some("five_hour") && !extra && crate::account_commands::upgrade_enabled() => {
            Some("/upgrade to keep using Claude Code".into())
        }
        _ => None,
    }
}

pub fn upsell(armed: bool, reset_passed: bool, window: Option<&str>) -> Option<String> {
    if !armed || reset_passed || plan().as_deref() != Some("pro") {
        return None;
    }
    let on = crate::config::growthbook_feature(UPSELL_GATE) == Some(Value::Bool(true));
    plan_nudge(window).filter(|_| on)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn served_copy_needs_its_when_slot() {
        assert_eq!(pick("waiting", Some(&Value::String("Back soon".into())), DEFAULT_WAITING), DEFAULT_WAITING);
        assert_eq!(pick("waiting", Some(&Value::String("Back {when}".into())), DEFAULT_WAITING), "Back {when}");
        assert_eq!(pick("credits", Some(&Value::String("  buy\u{200b}more ".into())), DEFAULT_CREDITS), "buy more");
    }
}
