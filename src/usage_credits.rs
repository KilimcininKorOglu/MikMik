use std::time::Duration;

use serde_json::{json, Value};

use crate::config;

const CREDIT_BILLING: [&str; 7] = [
    "stripe_subscription",
    "stripe_subscription_contracted",
    "stripe_subscription_enterprise_self_serve",
    "aws_marketplace",
    "c4e_consumption_trial",
    "apple_subscription",
    "google_play_subscription",
];

pub const PERSONAL_URL: &str = "https://claude.ai/settings/usage?from=cc_cli_limit_message";
pub const ADMIN_URL: &str = "https://claude.ai/admin-settings/usage";
const ADMIN_ROLES: [&str; 4] = ["admin", "billing", "owner", "primary_owner"];

pub const RENAMED: &str = "/extra-usage is now /usage-credits";
pub const INTERACTIVE_ONLY: &str = "Requesting usage credits notifies your organization admins. To review and send the request, run /usage-credits in an interactive Claude Code session.";

pub enum Check {
    Message(String),
    ConfirmAdminRequest(Option<Value>),
    Browser { url: &'static str, opened: bool },
}

pub fn enabled() -> bool {
    if crate::env_registry::env_bool("DISABLE_EXTRA_USAGE_COMMAND") {
        return false;
    }
    if !crate::tools::remote_trigger::claude_ai_subscriber() {
        return false;
    }
    config::global_oauth_account()
        .and_then(|account| account.get("billingType").and_then(Value::as_str).map(str::to_string))
        .is_some_and(|billing| CREDIT_BILLING.contains(&billing.as_str()))
}

pub(crate) fn plan() -> Option<String> {
    crate::oauth::load().and_then(|stored| stored.subscription_type)
}

pub fn organization_plan() -> bool {
    matches!(plan().as_deref(), Some("team" | "enterprise"))
}

pub(crate) fn manages_own_credits(plan: Option<&str>) -> bool {
    if matches!(plan, Some("max" | "pro")) {
        return true;
    }
    config::global_oauth_account()
        .and_then(|account| account.get("organizationRole").and_then(Value::as_str).map(str::to_string))
        .is_some_and(|role| ADMIN_ROLES.contains(&role.as_str()))
}

pub async fn check(open_in_browser: bool, print: bool) -> Check {
    let plan = plan();
    let organization = matches!(plan.as_deref(), Some("team" | "enterprise"));
    if organization && !manages_own_credits(plan.as_deref()) {
        return member_check(print).await;
    }
    let url = if organization { ADMIN_URL } else { PERSONAL_URL };
    if !open_in_browser || crate::bg_rv::background_session() {
        return Check::Browser { url, opened: false };
    }
    Check::Browser { url, opened: open_browser(url).await }
}

pub async fn headless_text() -> String {
    let check = check(!crate::usage_limits::session_ingress(), true).await;
    headless_answer(check, crate::usage_limits::hosted())
}

fn headless_answer(check: Check, hosted: bool) -> String {
    match check {
        Check::Message(text) => text,
        Check::ConfirmAdminRequest(_) => INTERACTIVE_ONLY.to_string(),
        Check::Browser { opened: true, .. } if hosted => "Browser opened to manage usage credits.".to_string(),
        Check::Browser { url, .. } if hosted => {
            if url == ADMIN_URL { "Manage usage credits in admin settings on the web." } else { "See Usage in Settings in the Claude app." }.to_string()
        }
        Check::Browser { url, opened: true } => {
            format!("Browser opened to manage usage credits. If it didn't open, visit: {url}")
        }
        Check::Browser { url, opened: false } => format!("Visit {url} to manage usage credits."),
    }
}

pub async fn renamed_text() -> String {
    format!("{RENAMED}\n\n{}", headless_text().await)
}

async fn member_check(print: bool) -> Check {
    let token = crate::cloud::claude_ai_token();
    let org = crate::cloud::organization_uuid();
    let extra = match &token {
        Some(token) => usage(token, print).await.and_then(|usage| usage.get("extra_usage").cloned()),
        None => None,
    };
    if let Some(extra) = extra.as_ref().filter(|extra| !extra.is_null()) {
        let reason = extra.get("disabled_reason").and_then(Value::as_str);
        match reason {
            Some("out_of_credits") => {
                return Check::Message("Your organization is out of usage credits. Contact your admin to add more.".to_string());
            }
            Some("org_level_disabled_until") if extra.get("spend_limit_reached") == Some(&Value::Bool(false)) => {}
            Some("org_level_disabled_until" | "org_spend_cap_reached") => {
                return Check::Message(
                    "Your organization's usage credit cap is reached for this period. Contact your admin to raise it.".to_string(),
                );
            }
            _ => {}
        }
        if truthy(extra.get("is_enabled")) && extra.get("monthly_limit") == Some(&Value::Null) {
            return Check::Message("Your organization already has unlimited usage credits. No request needed.".to_string());
        }
    }
    if let (Some(token), Some(org)) = (&token, &org) {
        let eligibility = org_request(token, org, "admin_requests/eligibility?request_type=limit_increase", None, print).await.ok();
        if eligibility.as_ref().and_then(|e| e.get("is_allowed")) == Some(&Value::Bool(false)) {
            return Check::Message("Usage credit requests are turned off for your organization.".to_string());
        }
        let pending = org_request(token, org, "admin_requests/me?request_type=limit_increase&statuses=pending", None, print).await.ok();
        if pending.as_ref().and_then(Value::as_array).is_some_and(|list| !list.is_empty()) {
            return Check::Message("You've already sent a usage credit request to your admin.".to_string());
        }
    }
    Check::ConfirmAdminRequest(extra.filter(|extra| !extra.is_null()))
}

pub(crate) fn truthy(value: Option<&Value>) -> bool {
    value.is_some_and(|v| !matches!(v, Value::Null | Value::Bool(false)) && *v != json!(0) && *v != json!(""))
}

pub fn ask(extra: Option<&Value>) -> &'static str {
    match extra {
        None => "turn on or increase your usage credits",
        Some(extra) if truthy(extra.get("is_enabled")) => "increase your usage credit limit",
        Some(_) => "turn on usage credits",
    }
}

pub async fn request_from_admin(extra: Option<&Value>) -> String {
    match file_admin_request(extra).await {
        AdminOutcome::Granted(line) if crate::auto_resume::armed() => format!("{line}."),
        AdminOutcome::Granted(line) => format!("{line} \u{b7} send a message to continue"),
        AdminOutcome::Filed(text) | AdminOutcome::Failed(text) => text,
    }
}

pub(crate) enum AdminOutcome {
    Granted(String),
    Filed(String),
    Failed(String),
}

pub(crate) async fn file_admin_request(extra: Option<&Value>) -> AdminOutcome {
    let (Some(token), Some(org)) = (crate::cloud::claude_ai_token(), crate::cloud::organization_uuid()) else {
        return AdminOutcome::Failed("Couldn't send your request. Try again later.".to_string());
    };
    let body = json!({ "request_type": "limit_increase", "details": null });
    let request = match org_request(&token, &org, "admin_requests", Some(body), false).await {
        Ok(request) => request,
        Err(Some(message)) => return AdminOutcome::Failed(message),
        Err(None) => return AdminOutcome::Failed("Couldn't send your request. Try again later.".to_string()),
    };
    if let Some(line) = granted_line(&request) {
        if request.get("approved_now") == Some(&Value::Bool(true)) {
            if crate::quota_state::current().status == "rejected" {
                tokio::time::sleep(Duration::from_millis(2000)).await;
            }
            let limits = crate::quota_state::current();
            let lifted = ["org_spend_cap_reached", "member_zero_credit_limit", "group_zero_credit_limit", "seat_tier_zero_credit_limit"];
            if limits.status == "rejected"
                && !limits.is_using_overage
                && limits.overage_scope.is_none()
                && limits.overage_disabled_reason.as_deref().is_some_and(|reason| lifted.contains(&reason))
            {
                crate::quota_state::grant_overage();
            }
        }
        return AdminOutcome::Granted(line);
    }
    AdminOutcome::Filed(
        match extra {
            None => "Request sent to your admin for usage credits.",
            Some(extra) if truthy(extra.get("is_enabled")) => "Request sent to your admin to increase your usage credit limit.",
            Some(_) => "Request sent to your admin to turn on usage credits.",
        }
        .to_string(),
    )
}

fn granted_line(request: &Value) -> Option<String> {
    if request.get("request_type").and_then(Value::as_str) != Some("limit_increase")
        || request.get("status").and_then(Value::as_str) != Some("approved")
    {
        return None;
    }
    let details = request.get("details")?;
    if details.get("approval_type").and_then(Value::as_str) != Some("pre_approved") {
        return None;
    }
    let granted = details.get("granted_limit").and_then(Value::as_f64)?;
    if granted <= 0.0 || granted.fract() != 0.0 || granted > 9_007_199_254_740_991.0 {
        return None;
    }
    let currency = details.get("currency").and_then(Value::as_str)?;
    if currency.len() != 3 || !currency.chars().all(|ch| ch.is_ascii_alphabetic()) {
        return None;
    }
    let usage_based = config::global_oauth_account()
        .is_some_and(|account| account.get("billingType").and_then(Value::as_str) == Some("usage_based"));
    let limit = if usage_based { "individual usage limit" } else { "individual spend limit" };
    let amount = crate::account_commands::money(granted, currency);
    let until = details
        .get("expires_at")
        .and_then(Value::as_str)
        .and_then(|at| chrono::DateTime::parse_from_rfc3339(at).ok())
        .filter(|at| at.timestamp_millis() > chrono::Utc::now().timestamp_millis())
        .map(|at| expiry(at.with_timezone(&chrono::Local)));
    Some(match until {
        Some(until) => format!("Your {limit} is now {amount} until {until}"),
        None => format!("Your {limit} is now {amount}"),
    })
}

fn expiry(at: chrono::DateTime<chrono::Local>) -> String {
    use chrono::{Datelike, Timelike};
    let now = chrono::Local::now();
    let hour = match at.hour() % 12 {
        0 => 12,
        hour => hour,
    };
    let minutes = if at.minute() == 0 { String::new() } else { format!(":{:02}", at.minute()) };
    let meridiem = if at.hour() < 12 { "am" } else { "pm" };
    let date = if at.year() == now.year() {
        at.format("%b %-d").to_string()
    } else {
        at.format("%b %-d, %Y").to_string()
    };
    format!("{date}, {hour}{minutes}{meridiem} ({})", local_zone_name())
}

pub(crate) fn local_zone_name() -> String {
    if let Some(zone) = crate::runtime_env::var("TZ").ok().map(|zone| zone.trim_start_matches(':').to_string()).filter(|zone| zone.contains('/')) {
        return zone;
    }
    std::fs::read_link("/etc/localtime")
        .ok()
        .and_then(|target| {
            let text = target.to_string_lossy().to_string();
            text.split_once("zoneinfo/").map(|(_, zone)| zone.to_string())
        })
        .unwrap_or_else(|| "UTC".to_string())
}

fn entrypoint_headers(builder: reqwest::RequestBuilder, print: bool) -> reqwest::RequestBuilder {
    builder
        .header("accept", "application/json, text/plain, */*")
        .header("content-type", "application/json")
        .header("user-agent", format!("claude-cli/{} (external, {})", config::VERSION, if print { "sdk-cli" } else { "cli" }))
        .header("accept-encoding", "gzip, compress, deflate, br")
        .header("connection", "close")
}

pub(crate) async fn usage(token: &str, print: bool) -> Option<Value> {
    usage_read(token, "", print).await.ok()
}

pub(crate) async fn usage_read(token: &str, query: &str, print: bool) -> Result<Value, Option<u16>> {
    let response = entrypoint_headers(crate::cloud::http_client().get(format!("{}/api/oauth/usage{query}", base_url())), print)
        .header("authorization", format!("Bearer {token}"))
        .header("anthropic-beta", "oauth-2025-04-20")
        .timeout(Duration::from_secs(5))
        .send()
        .await
        .map_err(|_| None)?;
    if !response.status().is_success() {
        return Err(Some(response.status().as_u16()));
    }
    response.json().await.map_err(|_| None)
}

async fn org_request(token: &str, org: &str, path: &str, body: Option<Value>, print: bool) -> Result<Value, Option<String>> {
    let (method, timeout) = match &body {
        Some(_) => (reqwest::Method::POST, None),
        None => (reqwest::Method::GET, Some(Duration::from_secs(15))),
    };
    let response = send_org(token, org, method, path, body.as_ref(), timeout, print).await.map_err(|_| None)?;
    let status = response.status();
    let answer: Option<Value> = response.json().await.ok();
    if status.is_success() {
        return answer.ok_or(None);
    }
    if status.as_u16() >= 500 {
        return Err(None);
    }
    Err(answer.as_ref().and_then(refusal_message))
}

async fn send_org(
    token: &str,
    org: &str,
    method: reqwest::Method,
    path: &str,
    body: Option<&Value>,
    timeout: Option<Duration>,
    print: bool,
) -> reqwest::Result<reqwest::Response> {
    let url = format!("{}/api/oauth/organizations/{org}/{path}", base_url());
    let mut builder = crate::cloud::http_client().request(method, url);
    if let Some(body) = body {
        builder = builder.json(body);
    }
    if let Some(timeout) = timeout {
        builder = builder.timeout(timeout);
    }
    entrypoint_headers(builder, print)
        .header("authorization", format!("Bearer {token}"))
        .header("anthropic-version", "2023-06-01")
        .header("anthropic-client-platform", if print { "claude_code_sdk" } else { "claude_code_cli" })
        .header("x-organization-uuid", org)
        .send()
        .await
}

pub(crate) struct OrgError {
    pub body: Option<Value>,
}

pub(crate) async fn org_call(
    method: reqwest::Method,
    path: &str,
    body: Option<&Value>,
    timeout: Option<Duration>,
) -> Result<Value, OrgError> {
    let unanswered = || OrgError { body: None };
    let (Some(mut token), Some(org)) = (crate::cloud::claude_ai_token(), crate::cloud::organization_uuid()) else {
        return Err(unanswered());
    };
    let mut retried = false;
    loop {
        let response = send_org(&token, &org, method.clone(), path, body, timeout, false).await.map_err(|_| unanswered())?;
        let status = response.status();
        if status == reqwest::StatusCode::UNAUTHORIZED && !retried && crate::oauth::refresh_stored(true).await {
            retried = true;
            if let Some(fresh) = crate::cloud::claude_ai_token().filter(|fresh| *fresh != token) {
                token = fresh;
                continue;
            }
        }
        let answer: Option<Value> = response.json().await.ok();
        if status.is_success() {
            return Ok(answer.unwrap_or(Value::Null));
        }
        return Err(OrgError { body: answer });
    }
}

pub(crate) async fn setup_overage_billing() -> bool {
    let setup = json!({ "org_monthly_spend_limit": 2000 });
    if org_call(reqwest::Method::POST, "setup_overage_billing", Some(&setup), Some(Duration::from_secs(30))).await.is_err() {
        return false;
    }
    let limit = json!({ "is_enabled": true });
    org_call(reqwest::Method::PUT, "overage_spend_limit", Some(&limit), None).await.is_ok()
}

fn refusal_message(data: &Value) -> Option<String> {
    let non_empty = |value: Option<&Value>| value.and_then(Value::as_str).filter(|text| !text.is_empty()).map(str::to_string);
    if let Some(message) = data.get("error").filter(|error| error.is_object()).and_then(|error| non_empty(error.get("message"))) {
        return Some(message);
    }
    ["message", "detail"].iter().find_map(|key| non_empty(data.get(*key)))
}

fn base_url() -> String {
    crate::oauth::endpoints()
        .map(|endpoints| endpoints.base_api_url)
        .unwrap_or_else(|_| "https://api.anthropic.com".to_string())
}

pub(crate) async fn open_browser(url: &str) -> bool {
    crate::platform::opener::open_url_async(url).await.ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_hosted_session_gets_no_web_address() {
        let shut = |url| Check::Browser { url, opened: false };
        assert_eq!(headless_answer(shut(ADMIN_URL), true), "Manage usage credits in admin settings on the web.");
        assert_eq!(headless_answer(shut(PERSONAL_URL), true), "See Usage in Settings in the Claude app.");
        assert_eq!(headless_answer(Check::Browser { url: PERSONAL_URL, opened: true }, true), "Browser opened to manage usage credits.");
        assert_eq!(headless_answer(shut(PERSONAL_URL), false), format!("Visit {PERSONAL_URL} to manage usage credits."));
        assert_eq!(
            headless_answer(Check::Browser { url: ADMIN_URL, opened: true }, false),
            format!("Browser opened to manage usage credits. If it didn't open, visit: {ADMIN_URL}")
        );
    }
}
