use std::time::Duration;

use serde_json::Value;

use super::{config, grouped, org_request, review_config, typical_cost_usd, API};

pub(crate) const START_FAILED: &str = "Ultrareview could not start the cloud session:";
pub(crate) const CANNOT_LAUNCH: &str = "Ultrareview cannot launch:";
pub(crate) const COULD_NOT_LAUNCH: &str = "Ultrareview could not launch:";
const EVAL_CONFINED: &str = "Cloud sessions are unavailable in an evaluation run.";
const RESTRICTED: &str = "Cloud sessions cannot be created from a --restricted session: they would not enforce it.";
pub(crate) const TRUST_WITHDRAWN: &str = "Ultrareview did not start: this folder isn't trusted here, and git can run programs it names. If you trust it, in VS Code choose Review trust in the panel or reload the window, then start a new session. With another host, start Claude Code without CLAUDE_CODE_IGNORE_PERSISTED_TRUST or --ignore-persisted-trust.";

pub(crate) fn preflight_refusal(token: Option<&str>) -> Option<(&'static str, &'static str)> {
    if config::essential_traffic_only() {
        return Some(("Ultrareview runs in a cloud session and is unavailable when essential-traffic-only mode is active.", "zdr"));
    }
    if crate::tips::provider() != "firstParty" {
        return Some(("Ultrareview runs in a cloud session and is unavailable on third-party providers.", "data_residency"));
    }
    if token.is_none_or(str::is_empty) {
        return Some(("Ultrareview requires a Claude.ai account. Run /login to authenticate.", "no_oauth_token"));
    }
    None
}

pub(crate) fn code_route_first() -> bool {
    config::growthbook_feature("tengu_ancient_pudding").and_then(|value| value.as_bool()) == Some(true)
}

pub(crate) async fn review_get(path: &str, token: &str, org: &str, timeout: Duration) -> Option<reqwest::Response> {
    if code_route_first() {
        let response = org_request(crate::cloud::http_client().get(format!("{API}/v1/code/ultrareview/{path}")), token, org)
            .timeout(timeout)
            .send()
            .await
            .ok()?;
        if response.status().as_u16() != 404 {
            return Some(response);
        }
    }
    org_request(crate::cloud::http_client().get(format!("{API}/v1/ultrareview/{path}")), token, org)
        .timeout(timeout)
        .send()
        .await
        .ok()
}

pub(crate) fn hooks_blocked_by() -> Option<String> {
    if review_config().get("refuse_where_hooks_blocked") == Some(&Value::Bool(false)) {
        return None;
    }
    if crate::runtime_env::var("ANTHROPIC_API_KEY").is_ok_and(|key| !key.is_empty())
        || crate::runtime_env::var("ANTHROPIC_AUTH_TOKEN").is_ok_and(|key| !key.is_empty())
    {
        return None;
    }
    if !crate::managed_settings::remote_verified() {
        return None;
    }
    let settings = crate::managed_settings::remote_session_raw()?;
    if settings.contains_key("policyHelpers") {
        return None;
    }
    if settings.get("disableAllHooks") == Some(&Value::Bool(true)) {
        return Some("disableAllHooks".into());
    }
    if settings.get("allowManagedHooksOnly") == Some(&Value::Bool(true)) {
        return Some("allowManagedHooksOnly".into());
    }
    match settings.get("strictPluginOnlyCustomization") {
        Some(Value::Bool(true)) => return Some("strictPluginOnlyCustomization".into()),
        Some(Value::Array(surfaces)) if surfaces.iter().any(|surface| surface.as_str() == Some("hooks")) => {
            return Some("strictPluginOnlyCustomization".into());
        }
        _ => {}
    }
    let env = settings.get("env").and_then(Value::as_object);
    ["CLAUDE_CODE_SAFE_MODE", "CLAUDE_CODE_SIMPLE"]
        .into_iter()
        .find(|name| {
            let value = env.and_then(|env| env.get(*name)).and_then(Value::as_str);
            crate::env_registry::parse_bool(value)
        })
        .map(|name| format!("env.{name}"))
}

pub(crate) fn hooks_refusal() -> Option<String> {
    let setting = hooks_blocked_by()?;
    Some(format!(
        "Your organization's managed settings ({setting}) block the hook that sends a cloud review's findings back. Nothing was launched or billed. Ask your administrator to change that setting. If it was changed just now, try again in a new Claude Code session."
    ))
}

pub(crate) fn restricted_refusal() -> Option<String> {
    let message = if config::restricted() {
        RESTRICTED
    } else if crate::runtime_env::var("CLAUDE_CODE_EVAL_CONFINED").is_ok_and(|value| !value.is_empty()) {
        EVAL_CONFINED
    } else {
        return None;
    };
    if !config::growthbook_safe_gate("tengu_joyful_whisper", true) {
        return None;
    }
    Some(format!("{START_FAILED} {message}"))
}

pub(crate) fn trust_check_on() -> bool {
    if crate::runtime_env::var("CLAUDE_CODE_DISABLE_ULTRAREVIEW_TRUST_CHECK").is_ok_and(|value| !value.is_empty()) {
        return false;
    }
    config::growthbook_safe_gate("tengu_twinkly_breeze", true)
}

pub(crate) fn trust_withdrawn() -> bool {
    crate::builtin_agents::print_mode() && crate::argv_fast::ignoring_persisted_trust() && trust_check_on()
}

fn currency_symbol(code: &str) -> String {
    match code {
        "USD" => "$".into(),
        "EUR" => "\u{20ac}".into(),
        "GBP" => "\u{a3}".into(),
        "JPY" => "\u{a5}".into(),
        "BRL" => "R$".into(),
        "CAD" => "CA$".into(),
        "AUD" => "A$".into(),
        "NZD" => "NZ$".into(),
        "SGD" => "S$".into(),
        other => format!("{other} "),
    }
}

pub(crate) fn money_whole(cents: f64, currency: &str) -> String {
    let code = currency.to_uppercase();
    let symbol = currency_symbol(&code);
    let amount = if matches!(code.as_str(), "JPY" | "KRW" | "VND") { cents } else { cents / 100.0 };
    format!("{symbol}{}", grouped(amount.round().max(0.0) as u64))
}

fn left_text(cents: f64, currency: &str) -> String {
    if cents < 100.0 {
        format!("Less than {}", money_whole(100.0, currency))
    } else {
        format!("About {}", money_whole((cents / 100.0).floor() * 100.0, currency))
    }
}

fn usd_rate(code: &str) -> Option<f64> {
    Some(match code {
        "USD" => 1.0,
        "EUR" => 1.176471,
        "GBP" => 1.333333,
        "BRL" => 0.181818,
        "CAD" => 0.714286,
        "AUD" => 0.645161,
        "NZD" => 0.588235,
        "SGD" => 0.769231,
        _ => return None,
    })
}

fn org_plan() -> bool {
    matches!(crate::oauth::load().and_then(|stored| stored.subscription_type).as_deref(), Some("team" | "enterprise"))
}

async fn fetch_usage(token: &str) -> Option<Value> {
    let response = crate::cloud::http_client()
        .get(format!("{API}/api/oauth/usage"))
        .header("accept", "application/json, text/plain, */*")
        .header("content-type", "application/json")
        .header("user-agent", format!("claude-cli/{} (external, cli)", config::VERSION))
        .bearer_auth(token)
        .header("anthropic-beta", "oauth-2025-04-20")
        .send()
        .await
        .ok()?;
    if !response.status().is_success() {
        return None;
    }
    response.json::<Value>().await.ok()
}

async fn fetch_prepaid(token: &str, org: &str) -> Option<Value> {
    let response = org_request(crate::cloud::http_client().get(format!("{API}/api/oauth/organizations/{org}/prepaid/credits")), token, org)
        .timeout(Duration::from_secs(5))
        .send()
        .await
        .ok()?;
    if !response.status().is_success() {
        return None;
    }
    let body = response.json::<Value>().await.ok()?;
    body.get("amount").and_then(Value::as_f64).is_some().then_some(body)
}

fn is_usd(value: Option<&Value>) -> bool {
    value.and_then(Value::as_str).is_some_and(|code| code.eq_ignore_ascii_case("usd"))
}

fn credits_left(extra: Option<&Value>, prepaid: Option<&Value>) -> Option<f64> {
    let extra = extra.filter(|extra| extra.is_object())?;
    let enabled = extra.get("is_enabled") == Some(&Value::Bool(true));
    let readable = enabled
        || matches!(
            extra.get("disabled_reason").and_then(Value::as_str),
            Some("org_level_disabled_until" | "org_spend_cap_reached" | "out_of_credits")
        );
    if !readable || !is_usd(extra.get("currency")) {
        return None;
    }
    if !enabled {
        return Some(0.0);
    }
    let prepaid = prepaid.filter(|prepaid| is_usd(prepaid.get("currency")))?;
    let remaining = match (extra.get("monthly_limit"), extra.get("used_credits")) {
        (Some(Value::Null), _) => f64::INFINITY,
        (Some(limit), Some(used)) if limit.is_number() && used.is_number() => {
            limit.as_f64().unwrap_or(0.0) - used.as_f64().unwrap_or(0.0)
        }
        _ => return None,
    };
    let reload = prepaid.pointer("/auto_reload_settings/enabled") == Some(&Value::Bool(true));
    let balance = if reload { f64::INFINITY } else { prepaid.get("amount").and_then(Value::as_f64).unwrap_or(0.0) };
    let left = remaining.min(balance);
    left.is_finite().then(|| left.max(0.0))
}

pub(crate) async fn credits_left_cents(token: &str, org: &str) -> Option<f64> {
    typical_cost_usd()?;
    if org_plan() {
        return None;
    }
    let both = async { tokio::join!(fetch_usage(token), fetch_prepaid(token, org)) };
    let Ok((usage, prepaid)) = tokio::time::timeout(Duration::from_millis(3000), both).await else {
        crate::skills::debug_log_line("ultrareview: usage credits read timed out");
        return None;
    };
    credits_left(usage.as_ref().and_then(|usage| usage.get("extra_usage")), prepaid.as_ref())
}

pub(crate) struct CreditNote {
    pub text: String,
    pub falls_short: bool,
}

pub(crate) async fn usage_credit_note(token: &str, org: &str) -> Option<CreditNote> {
    let typical = typical_cost_usd();
    if org_plan() {
        let mut text = "If this review reaches a spend limit set by your organization, it can stop early, with few or no findings, and what it has used stays billed.".to_string();
        if let Some(typical) = typical {
            match tokio::time::timeout(Duration::from_millis(3000), fetch_usage(token)).await {
                Err(_) => crate::skills::debug_log_line("ultrareview: spend limit read timed out"),
                Ok(usage) => {
                    let extra = usage.as_ref().and_then(|usage| usage.get("extra_usage"));
                    let code = extra
                        .and_then(|extra| extra.get("currency"))
                        .and_then(Value::as_str)
                        .map(str::to_uppercase)
                        .unwrap_or_default();
                    let limit = extra.and_then(|extra| extra.get("monthly_limit")).filter(|v| v.is_number()).and_then(Value::as_f64);
                    let used = extra.and_then(|extra| extra.get("used_credits")).filter(|v| v.is_number()).and_then(Value::as_f64);
                    let enabled = extra.and_then(|extra| extra.get("is_enabled")) == Some(&Value::Bool(true));
                    if let (true, Some(rate), Some(limit), Some(used)) = (enabled, usd_rate(&code), limit, used) {
                        let left = (limit - used).max(0.0);
                        let cost = (typical * 100) as f64;
                        if left * rate < cost {
                            text = format!(
                                "{} is left of your monthly spend limit, which an organization admin can raise. A review usually uses about {}{}. At that limit it stops, with few or no findings, and what it has used stays billed.",
                                left_text(left, &code),
                                money_whole(cost, "USD"),
                                if code == "USD" { "" } else { " USD" }
                            );
                        }
                    }
                }
            }
        }
        return Some(CreditNote { text, falls_short: false });
    }
    let typical = typical?;
    let left = credits_left_cents(token, org).await?;
    let cost = (typical * 100) as f64;
    if left >= cost {
        return None;
    }
    Some(CreditNote {
        text: format!(
            "{} of usage credits left. A review usually uses about {} and stops if credits run out.",
            left_text(left, "USD"),
            money_whole(cost, "USD")
        ),
        falls_short: true,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn money() {
        assert_eq!(money_whole(123_456.0, "usd"), "$1,235");
        assert_eq!(money_whole(500.0, "JPY"), "\u{a5}500");
        assert_eq!(money_whole(1000.0, "CHF"), "CHF 10");
        assert_eq!(left_text(99.0, "USD"), "Less than $1");
        assert_eq!(left_text(1_999.0, "EUR"), "About \u{20ac}19");
    }

    #[test]
    fn credits() {
        let prepaid = json!({"amount": 500, "currency": "USD"});
        let extra = json!({"is_enabled": true, "currency": "usd", "monthly_limit": 2000, "used_credits": 1800});
        assert_eq!(credits_left(Some(&extra), Some(&prepaid)), Some(200.0));
        let off = json!({"is_enabled": false, "currency": "USD", "disabled_reason": "out_of_credits"});
        assert_eq!(credits_left(Some(&off), None), Some(0.0));
        let unknown = json!({"is_enabled": false, "currency": "USD"});
        assert_eq!(credits_left(Some(&unknown), None), None);
        let reload = json!({"amount": 1, "currency": "USD", "auto_reload_settings": {"enabled": true}});
        let unlimited = json!({"is_enabled": true, "currency": "USD", "monthly_limit": null});
        assert_eq!(credits_left(Some(&unlimited), Some(&reload)), None);
    }
}
