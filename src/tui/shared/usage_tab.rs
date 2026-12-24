//! The usage figures that `/usage` prints with and without a screen.

use serde_json::Value;

pub fn scan_denial() -> Option<String> {
    use crate::policy_limits as policy;
    let kind = policy::deny_kind(SCAN_POLICY)?;
    if kind == policy::DenyKind::OrgDenied && policy::tainted("hipaa") {
        return Some(HIPAA_SCAN_REASON.to_string());
    }
    let (label, verb) = policy::label(SCAN_POLICY);
    Some(policy::denied(SCAN_POLICY).unwrap_or_else(|| format!("{label} {verb} unavailable right now.")))
}

const SCAN_POLICY: &str = "allow_usage_transcript_scan";
const HIPAA_SCAN_REASON: &str =
    "Not shown under your organization's policy: this breakdown is built by scanning the session transcripts saved on this machine.";

pub fn used_text(utilization: f64, precise: Option<f64>) -> String {
    let whole = utilization.floor();
    if let Some(precise) = precise {
        if precise.ceil() == whole && whole < 100.0 && flag("tengu_rustling_swing") {
            return format!("{precise:.1}% used");
        }
    }
    format!("{}% used", whole as i64)
}

pub fn elapsed_mark(window: &str, resets_at: Option<&str>) -> Option<(f64, String)> {
    elapsed_mark_at(window, resets_at, None)
}

pub fn elapsed_mark_at(window: &str, resets_at: Option<&str>, at_ms: Option<i64>) -> Option<(f64, String)> {
    const MINUTE: i64 = 60_000;
    let span = if window == "session" { 300 * MINUTE } else { 7 * 24 * 60 * MINUTE };
    let resets = chrono::DateTime::parse_from_rfc3339(resets_at?).ok()?.timestamp_millis();
    let now = chrono::Utc::now().timestamp_millis();
    let elapsed = span - (resets - at_ms.unwrap_or(now));
    let ratio = elapsed as f64 / span as f64;
    if !(ratio >= 0.01 && ratio < 1.0 && resets > now) || !flag("tengu_witty_meteor") {
        return None;
    }
    if window == "week" {
        return Some((ratio, format!("day {} of 7", (ratio * 7.0).floor() as i64 + 1)));
    }
    let shown = elapsed - elapsed % MINUTE;
    Some((ratio, format!("{} of {}", trimmed_duration(shown), trimmed_duration(span))))
}

pub fn trimmed_duration(ms: i64) -> String {
    let (hours, minutes) = (ms / 3_600_000, ms % 3_600_000 / 60_000);
    match (hours, minutes) {
        (0, minutes) => format!("{minutes}m"),
        (hours, 0) => format!("{hours}h"),
        (hours, minutes) => format!("{hours}h {minutes}m"),
    }
}

pub fn overage_included_models() -> Vec<String> {
    match crate::config::growthbook_feature("tengu_usage_overage_included_models") {
        None | Some(Value::Null) => {
            if !crate::config::growthbook_enabled() {
                ["Fable", "Fable 5", "Fable 5.1"].iter().map(|name| name.to_string()).collect()
            } else {
                Vec::new()
            }
        }
        Some(Value::Array(names)) => names.iter().filter_map(Value::as_str).map(str::to_string).collect(),
        Some(_) => Vec::new(),
    }
}

pub fn model_weeks(limits: Option<&Value>, models: &[String]) -> Vec<(String, String, Value)> {
    let models: Vec<String> = models.iter().map(|name| name.to_lowercase()).collect();
    let Some(limits) = limits.and_then(Value::as_array).filter(|_| !models.is_empty()) else { return Vec::new() };
    limits
        .iter()
        .filter(|limit| limit.get("kind").and_then(Value::as_str) == Some("weekly_scoped"))
        .filter_map(|limit| {
            let name = limit.pointer("/scope/model/display_name")?.as_str()?;
            models.contains(&name.to_lowercase()).then(|| {
                (
                    format!("Current week ({name})"),
                    name.to_string(),
                    serde_json::json!({
                        "utilization": limit.get("percent").cloned().unwrap_or(Value::Null),
                        "utilization_precise": limit.get("percent_precise").cloned().unwrap_or(Value::Null),
                        "resets_at": limit.get("resets_at").cloned().unwrap_or(Value::Null),
                    }),
                )
            })
        })
        .collect()
}

pub fn flag(name: &str) -> bool {
    crate::usage_credits::truthy(crate::config::growthbook_feature(name).as_ref())
}
