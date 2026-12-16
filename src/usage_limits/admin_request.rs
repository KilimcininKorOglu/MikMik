use std::time::Duration;

use serde_json::{json, Value};

use super::{call, plan, Answer, CallError};

const LINK_GATE: &str = "tengu_eager_stroustrup";
const MAX_URL: usize = 1024;
const MAX_HOST: usize = 64;
pub const POOL_BUDGET: &str = "team's pooled group budget";
pub const INTERACTIVE_ONLY: &str = "Requesting usage credits notifies your organization admins. To review and send the request, run /usage-credits in an interactive Claude Code session.";
pub const PAUSED: &str = "Usage is paused for your organization. For help, please contact support.";
pub const SEND_FAILED: &str = "Couldn't send your request. Try again later.";
pub const ALREADY_APPROVED: &str =
    "Your admin approved your request a few minutes ago. Send a message to try again. If you're still blocked, ask your admin directly.";
pub const ROW_TIMEOUT_MS: u64 = 3000;
const GRANT_SETTLE_MS: u64 = 2000;
const LIFTED: [&str; 4] = ["org_spend_cap_reached", "member_zero_credit_limit", "group_zero_credit_limit", "seat_tier_zero_credit_limit"];

pub fn raise_pool() -> String {
    format!("raise your {POOL_BUDGET}")
}

pub fn pool_sent() -> String {
    format!("Request sent to your admin to {}.", raise_pool())
}
pub fn pool_refused() -> String {
    format!("Couldn't send your request to {}. Ask your admin directly.", raise_pool())
}
pub fn pool_failed() -> String {
    format!("Couldn't send your request to {}. Try again later.", raise_pool())
}
pub fn pool_raised() -> String {
    format!(
        "Your admin raised your {POOL_BUDGET} a few minutes ago. Send a message to try again. If you're still blocked, ask your admin directly."
    )
}

#[derive(Clone, Debug, PartialEq)]
pub struct RequestPage {
    pub href: String,
    pub host: String,
}

fn public_host(host: &str) -> bool {
    let Some((head, last)) = host.rsplit_once('.') else { return false };
    !head.is_empty()
        && head.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'.' || b == b'-')
        && last != "localhost"
        && !last.is_empty()
        && last.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        && last.bytes().any(|b| b.is_ascii_lowercase())
}

fn anthropic_host(host: &str) -> bool {
    let suffixes = ["claude.ai", "claude.app", "claude.com", "claude.new", "claude.site", "clau.de", "claudeusercontent.com", "anthropic.com"];
    suffixes.iter().any(|suffix| host == *suffix || host.ends_with(&format!(".{suffix}")))
}

pub fn request_page(url: Option<&Value>) -> Option<RequestPage> {
    let text = url?.as_str()?;
    if text.len() > MAX_URL
        || !text.to_ascii_lowercase().starts_with("https://")
        || text.chars().any(|c| c.is_whitespace() || c == '\\' || c.is_control() || is_format(c))
    {
        return None;
    }
    let authority = text[8..].split(['/', '?', '#']).next().unwrap_or_default();
    if authority.is_empty() || authority.contains('@') {
        return None;
    }
    let parsed = reqwest::Url::parse(text).ok()?;
    let hostname = parsed.host_str()?.to_string();
    let href = parsed.to_string();
    if anthropic_host(&hostname) || href.len() > MAX_URL || !public_host(&hostname) || hostname.len() > MAX_HOST {
        return None;
    }
    let host = match parsed.port() {
        Some(port) => format!("{hostname}:{port}"),
        None => hostname,
    };
    Some(RequestPage { href, host })
}

fn is_format(c: char) -> bool {
    matches!(c, '\u{00ad}' | '\u{0600}'..='\u{0605}' | '\u{061c}' | '\u{06dd}' | '\u{070f}' | '\u{180e}' | '\u{200b}'..='\u{200f}'
        | '\u{202a}'..='\u{202e}' | '\u{2060}'..='\u{2064}' | '\u{2066}'..='\u{206f}' | '\u{feff}' | '\u{fff9}'..='\u{fffb}')
}

pub fn shown_page(extra_usage: Option<&Value>) -> Option<RequestPage> {
    let page = request_page(extra_usage.and_then(|extra| extra.get("kind_fountain_url")))?;
    if super::hosted() {
        return None;
    }
    (crate::config::growthbook_feature(LINK_GATE) == Some(Value::Bool(true))).then_some(page)
}

pub fn page_text(page: &RequestPage) -> String {
    format!("Your organization takes requests for more usage at {}", page.href)
}

pub fn page_label(page: &RequestPage) -> String {
    format!("Request more usage at {}", page.host)
}

pub async fn open_page(page: &RequestPage, open: bool) -> String {
    if open && crate::usage_credits::open_browser(&page.href).await {
        return format!("Opened {} in your browser to request more usage.", page.host);
    }
    page_text(page)
}

fn outcome(status: u16) -> &'static str {
    match status {
        201 => "filed",
        200 => "already_filed",
        401 | 408 | 429 => "failed",
        s if s >= 500 => "failed",
        s if s >= 400 => "refused",
        s if (200..300).contains(&s) => "filed",
        _ => "failed",
    }
}

fn plain_line(text: &str) -> Option<String> {
    (text.encode_utf16().count() <= 1024 && !text.chars().any(|c| c == '\n' || c == '\r' || c.is_control()))
        .then(|| text.to_string())
}

fn service_message(body: Option<&Value>) -> Option<String> {
    let body = body?;
    let text = body
        .get("message")
        .and_then(Value::as_str)
        .or_else(|| body.get("error").and_then(|e| e.get("message")).and_then(Value::as_str))?;
    plain_line(text)
}

fn error_code(body: Option<&Value>) -> Option<&str> {
    body?.get("error")?.get("details")?.get("error_code")?.as_str()
}

#[derive(Clone, Debug, PartialEq)]
pub struct Filed {
    pub value: String,
    pub filed: bool,
    pub outcome: &'static str,
    pub grant_line: Option<String>,
}

fn grant(request: &Value) -> Option<(String, String, bool)> {
    if request.get("request_type").and_then(Value::as_str) != Some("limit_increase") || request.get("status").and_then(Value::as_str) != Some("approved") {
        return None;
    }
    let details = request.get("details")?;
    if details.get("approval_type").and_then(Value::as_str) != Some("pre_approved") {
        return None;
    }
    let granted = details.get("granted_limit").and_then(Value::as_f64).filter(|g| *g > 0.0 && g.fract() == 0.0 && *g <= 9_007_199_254_740_991.0)?;
    let currency = details.get("currency").and_then(Value::as_str).filter(|c| c.len() == 3 && c.bytes().all(|b| b.is_ascii_alphabetic()))?;
    let limit = if super::usage_based() { "individual usage limit" } else { "individual spend limit" };
    let amount = crate::account_commands::money(granted, currency);
    let until = details
        .get("expires_at")
        .and_then(Value::as_str)
        .and_then(|at| super::parse_ms(Some(at)))
        .filter(|at| *at > super::now_ms())
        .and_then(|at| super::when(at / 1000.0, true, true, true));
    let short = format!("Your {limit} is now {amount}");
    let line = match until {
        Some(until) => format!("{short} until {until}"),
        None => short.clone(),
    };
    Some((line, short, request.get("approved_now") == Some(&Value::Bool(true))))
}

pub async fn file(extra_usage: Option<&Value>, group: Option<&str>) -> Filed {
    let mut body = json!({ "request_type": "limit_increase", "details": null });
    if let Some(group) = group {
        body["group_uuid"] = json!(group);
    }
    let answer = call(
        reqwest::Method::POST,
        "/api/oauth/organizations/:orgUUID/admin_requests",
        Some(&body),
        &[("content-type", "application/json".into())],
        Duration::from_secs(30),
    )
    .await;
    let failed = |value: String| Filed { value, filed: false, outcome: "failed", grant_line: None };
    let Answer { status, body: request, .. } = match answer {
        Ok(answer) => answer,
        Err(CallError::NoAuth(detail)) if group.is_none() => return Filed { value: detail, filed: false, outcome: "failed", grant_line: None },
        Err(_) => return failed(if group.is_some() { pool_failed() } else { SEND_FAILED.into() }),
    };
    if !(200..300).contains(&status) {
        super::warn(&format!("Admin request rejected: HTTP {status}"));
        let outcome = outcome(status);
        if error_code(request.as_ref()) == Some("admin_request_admin_can_act") {
            let manage = if super::hosted() {
                "Manage usage credits in admin settings on the web.".to_string()
            } else {
                format!("Visit {} to manage usage credits for your organization.", credits_url())
            };
            return Filed { value: format!("No request sent, because you have billing access. {manage}"), filed: false, outcome, grant_line: None };
        }
        if group.is_some() {
            return Filed { value: if outcome == "failed" { pool_failed() } else { pool_refused() }, filed: false, outcome, grant_line: None };
        }
        let message = if status < 500 { service_message(request.as_ref()) } else { None };
        return Filed { value: message.unwrap_or_else(|| SEND_FAILED.into()), filed: false, outcome, grant_line: None };
    }
    let request = request.unwrap_or(Value::Null);
    if let Some(group) = group {
        let details = request.get("details");
        let pooled = request.get("request_type").and_then(Value::as_str) == Some("limit_increase")
            && details.and_then(|d| d.get("scope")).and_then(Value::as_str) == Some("group_pool")
            && details.and_then(|d| d.get("group_uuid")).and_then(Value::as_str) == Some(group)
            && matches!(request.get("status").and_then(Value::as_str), Some("pending" | "approved"));
        if !pooled {
            return Filed { value: pool_refused(), filed: false, outcome: "refused", grant_line: None };
        }
        if request.get("status").and_then(Value::as_str) == Some("approved") {
            return Filed { value: pool_raised(), filed: true, outcome: outcome(status), grant_line: None };
        }
    }
    let Some((line, _short, fresh)) = grant(&request) else {
        let value = if group.is_some() {
            pool_sent()
        } else if status != 201 && request.get("status").and_then(Value::as_str) == Some("approved") {
            ALREADY_APPROVED.to_string()
        } else {
            match extra_usage {
                None => "Request sent to your admin for usage credits.".into(),
                Some(extra) if crate::usage_credits::truthy(extra.get("is_enabled")) => {
                    "Request sent to your admin to increase your usage credit limit.".into()
                }
                Some(_) => "Request sent to your admin to turn on usage credits.".into(),
            }
        };
        return Filed { value, filed: true, outcome: if status == 201 { "filed" } else { outcome(status) }, grant_line: None };
    };
    if fresh {
        if crate::quota_state::current().status == "rejected" {
            tokio::time::sleep(Duration::from_millis(GRANT_SETTLE_MS)).await;
        }
        let limits = crate::quota_state::current();
        if limits.status == "rejected"
            && !limits.is_using_overage
            && limits.overage_scope.is_none()
            && limits.overage_disabled_reason.as_deref().is_some_and(|reason| LIFTED.contains(&reason))
        {
            crate::quota_state::grant_overage();
        }
    }
    let value = if crate::auto_resume::armed() { format!("{line}.") } else { format!("{line} \u{b7} send a message to continue") };
    Filed { value, filed: true, outcome: "granted", grant_line: Some(format!("{line}.")) }
}

fn credits_url() -> &'static str {
    let organization = matches!(plan().as_deref(), Some("team" | "enterprise"));
    let single_seat = crate::config::global_oauth_account()
        .and_then(|account| account.get("singleSeatTeam").and_then(Value::as_bool))
        .unwrap_or(false);
    if organization && !single_seat {
        "https://claude.ai/admin-settings/usage"
    } else {
        "https://claude.ai/settings/usage?from=cc_cli_limit_message"
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Check {
    Message { value: String, reason: Option<&'static str>, page: Option<RequestPage> },
    Confirm { extra_usage: Option<Value>, checked: bool, pool_group: Option<String> },
}

pub async fn member_check(request_page_on: bool, skip_usage_read: bool) -> Check {
    if daily_cap_paused() {
        return Check::Message { value: PAUSED.into(), reason: None, page: None };
    }
    let enterprise = plan().as_deref() == Some("enterprise");
    let pool_group = pool_group();
    let mut checked = true;
    let mut extra = None;
    if !skip_usage_read {
        let read = if request_page_on && enterprise { super::UsageRead::KindFountain } else { super::UsageRead::Plain };
        match call(reqwest::Method::GET, &read.path(), None, &[], Duration::from_secs(5)).await {
            Ok(answer) if answer.ok() => {
                extra = answer.body.as_ref().and_then(|body| body.get("extra_usage")).cloned().filter(|e| !e.is_null());
                checked &= answer.body.as_ref().is_some_and(|body| body.get("extra_usage").is_some());
            }
            _ => {
                checked = false;
                super::warn("extra-usage: fetchUtilization failed, falling through to ask user");
            }
        }
    }
    let page = |value: String, reason: &'static str| Check::Message {
        page: if request_page_on { shown_page(extra.as_ref()) } else { None },
        value,
        reason: Some(reason),
    };
    if extra.as_ref().and_then(|e| e.get("daily_cap_notice")).is_some_and(|n| crate::usage_credits::truthy(Some(n))) {
        return Check::Message { value: PAUSED.into(), reason: None, page: None };
    }
    if let Some(extra_usage) = &extra {
        match extra_usage.get("disabled_reason").and_then(Value::as_str) {
            Some("out_of_credits") => {
                return Check::Message {
                    value: "Your organization is out of usage credits. Contact your admin to add more.".into(),
                    reason: Some("out_of_credits"),
                    page: None,
                }
            }
            Some("org_level_disabled_until") if extra_usage.get("spend_limit_reached") == Some(&Value::Bool(false)) => {}
            Some("org_level_disabled_until" | "org_spend_cap_reached") => {
                return page(
                    "Your organization's usage credit cap is reached for this period. Contact your admin to raise it.".into(),
                    "org_cap_reached",
                )
            }
            _ => {}
        }
        if pool_group.is_none() && crate::usage_credits::truthy(extra_usage.get("is_enabled")) && extra_usage.get("monthly_limit") == Some(&Value::Null) {
            return Check::Message { value: "Your organization already has unlimited usage credits. No request needed.".into(), reason: Some("unlimited"), page: None };
        }
    }
    match call(reqwest::Method::GET, "/api/oauth/organizations/:orgUUID/admin_requests/eligibility?request_type=limit_increase", None, &[], Duration::from_secs(15)).await {
        Ok(answer) if answer.ok() => {
            let allowed = answer.body.as_ref().and_then(|body| body.get("is_allowed"));
            if allowed == Some(&Value::Bool(false)) {
                return page("Usage credit requests are turned off for your organization.".into(), "requests_off");
            }
            checked &= allowed == Some(&Value::Bool(true));
        }
        _ => {
            checked = false;
            super::warn("Extra usage eligibility check failed");
        }
    }
    match call(
        reqwest::Method::GET,
        "/api/oauth/organizations/:orgUUID/admin_requests/me?request_type=limit_increase&statuses=pending",
        None,
        &[],
        Duration::from_secs(15),
    )
    .await
    {
        Ok(answer) if answer.ok() => {
            let pending: Vec<Value> = answer.body.as_ref().and_then(Value::as_array).cloned().unwrap_or_default();
            let mine = pending.iter().filter(|request| match &pool_group {
                None => true,
                Some(group) => {
                    request.get("request_type").and_then(Value::as_str) == Some("limit_increase")
                        && request.get("details").and_then(|d| d.get("scope")).and_then(Value::as_str) == Some("group_pool")
                        && request.get("details").and_then(|d| d.get("group_uuid")).and_then(Value::as_str) == Some(group.as_str())
                }
            });
            if mine.count() > 0 {
                let value = match pool_group {
                    None => "You've already sent a usage credit request to your admin.".to_string(),
                    Some(_) => format!("You've already asked your admin to {}.", raise_pool()),
                };
                return Check::Message { value, reason: Some("pending"), page: None };
            }
            checked &= answer.body.as_ref().is_some_and(Value::is_array);
        }
        _ => {
            checked = false;
            super::warn("Failed to fetch pending admin requests");
        }
    }
    Check::Confirm { extra_usage: extra, checked, pool_group }
}

fn pool_group() -> Option<String> {
    crate::rate_limits::current().overage_group
}

fn daily_cap_paused() -> bool {
    crate::rate_limits::current().daily_cap_paused
}

#[derive(Clone, Debug, PartialEq)]
pub enum MenuRow {
    Sentence(String),
    Live { extra_usage: Option<Value> },
    Unknown,
}

pub async fn menu_row() -> Option<MenuRow> {
    let manages = crate::usage_credits::manages_own_credits(plan().as_deref());
    let limits = crate::quota_state::current();
    if !crate::usage_credits::enabled()
        || manages
        || plan().as_deref() != Some("team")
        || super::background()
        || super::essential_traffic()
        || limits.overage_scope.as_deref() == Some("group_pool")
    {
        return None;
    }
    Some(match super::within(ROW_TIMEOUT_MS, member_check(false, false)).await {
        Some(Check::Message { value, .. }) => MenuRow::Sentence(value),
        Some(Check::Confirm { extra_usage, checked: true, .. }) => MenuRow::Live { extra_usage },
        _ => MenuRow::Unknown,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_page_refuses_anthropic_and_odd_urls() {
        let page = |url: &str| request_page(Some(&Value::String(url.into())));
        assert_eq!(page("https://requests.example.com/usage").map(|p| p.host), Some("requests.example.com".into()));
        assert!(page("https://claude.ai/admin").is_none());
        assert!(page("https://evil.anthropic.com/x").is_none());
        assert!(page("http://requests.example.com").is_none());
        assert!(page("https://user@requests.example.com").is_none());
        assert!(page("https://localhost/x").is_none());
    }

    #[test]
    fn filed_status_counts() {
        assert_eq!(outcome(201), "filed");
        assert_eq!(outcome(200), "already_filed");
        assert_eq!(outcome(403), "refused");
        assert_eq!(outcome(429), "failed");
    }
}
