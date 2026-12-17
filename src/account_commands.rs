use std::sync::Mutex;
use std::time::Duration;

use serde_json::{json, Value};

use crate::config::{self, VERSION};

const ACCEPT: &str = "application/json, text/plain, */*";
const ACCEPT_ENCODING: &str = "gzip, compress, deflate, br";
const OAUTH_BETA: &str = "oauth-2025-04-20";
const CACHE_TTL_MS: i64 = 86_400_000;
const PASSES_CAMPAIGN: &str = "claude_code_guest_pass";

pub const PRIVACY_REVIEW: &str =
    "Review and manage your privacy settings at https://claude.ai/settings/data-privacy-controls";
pub const PRIVACY_UNAVAILABLE: &str =
    "Unable to fetch your privacy settings at this time. Check https://claude.ai/settings/data-privacy-controls";

use crate::util::now_ms_i64 as now_ms;

fn truthy(value: Option<&Value>) -> bool {
    value.is_some_and(|v| !matches!(v, Value::Null | Value::Bool(false)) && *v != json!(0) && *v != json!(""))
}

fn plan() -> Option<String> {
    crate::oauth::load().and_then(|stored| stored.subscription_type)
}

fn consumer_plan() -> bool {
    matches!(plan().as_deref(), Some("max" | "pro"))
}

fn subscriber() -> bool {
    crate::tools::remote_trigger::claude_ai_subscriber()
}

fn account_field(key: &str) -> Option<String> {
    config::global_oauth_account()?
        .get(key)?
        .as_str()
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

fn profile_scope() -> bool {
    crate::oauth::load().is_some_and(|stored| stored.scopes.iter().any(|scope| scope == "user:profile"))
}

pub fn upgrade_enabled() -> bool {
    subscriber()
        && !truthy(config::growthbook_feature("tengu_idle_amber_finch").as_ref())
        && !crate::env_registry::env_bool("DISABLE_UPGRADE_COMMAND")
        && plan().as_deref() != Some("enterprise")
}

pub fn privacy_enabled() -> bool {
    subscriber() && consumer_plan()
}

pub fn upgrade_url(campaign: &str) -> String {
    format!("https://claude.ai/upgrade/max?utm_source=claude_code&utm_medium=cli&utm_campaign={campaign}")
}

pub async fn on_top_max_plan() -> bool {
    let Some(stored) = crate::oauth::load() else { return false };
    if let (Some(plan), Some(tier)) = (stored.subscription_type.as_deref(), stored.rate_limit_tier.as_deref()) {
        return plan == "max" && tier == "default_claude_max_20x";
    }
    if stored.access_token.is_empty() {
        return false;
    }
    let Ok(endpoints) = crate::oauth::endpoints() else { return false };
    let Some(profile) = crate::oauth::fetch_profile(&endpoints, &stored.access_token).await else { return false };
    let organization = profile.raw.get("organization");
    organization.and_then(|o| o.get("organization_type")).and_then(Value::as_str) == Some("claude_max")
        && organization.and_then(|o| o.get("rate_limit_tier")).and_then(Value::as_str) == Some("default_claude_max_20x")
}

pub fn top_plan_text() -> &'static str {
    if crate::usage_credits::enabled() {
        "You\u{2019}re already on the highest Max subscription plan. For additional usage, run /usage-credits."
    } else {
        "You are already on the highest Max subscription plan. For additional usage, run /login to switch to an API usage-billed account."
    }
}

fn client() -> reqwest::Client {
    crate::onboarding::provider::extra_roots(crate::runtime_env::http_builder()).build().unwrap_or_default()
}

fn base_api_url() -> String {
    crate::oauth::endpoints()
        .map(|endpoints| endpoints.base_api_url)
        .unwrap_or_else(|_| "https://api.anthropic.com".to_string())
}

fn account_request(builder: reqwest::RequestBuilder, token: &str) -> reqwest::RequestBuilder {
    builder
        .header("accept", ACCEPT)
        .header("accept-encoding", ACCEPT_ENCODING)
        .header("connection", "close")
        .header("user-agent", format!("claude-cli/{VERSION} (external, cli)"))
        .header("authorization", format!("Bearer {token}"))
        .header("anthropic-beta", OAUTH_BETA)
}

pub(crate) fn client_os() -> &'static str {
    match crate::runtime_env::var("CLAUDE_CODE_HOST_PLATFORM").as_deref() {
        Ok("win32") => "win32",
        Ok("darwin") => "darwin",
        Ok("linux") => "linux",
        _ if cfg!(target_os = "macos") => "darwin",
        _ if cfg!(target_os = "windows") => "win32",
        _ => "linux",
    }
}

fn token() -> Option<String> {
    crate::oauth::load().map(|stored| stored.access_token).filter(|token| !token.is_empty())
}

async fn send_refreshing(build: impl Fn(&str) -> reqwest::RequestBuilder) -> Option<reqwest::Response> {
    let first = token()?;
    let response = build(&first).send().await.ok()?;
    if response.status() != reqwest::StatusCode::UNAUTHORIZED || !crate::oauth::refresh_stored(true).await {
        return Some(response);
    }
    match token() {
        Some(fresh) if fresh != first => build(&fresh).send().await.ok(),
        _ => Some(response),
    }
}

static GROVE_CONFIG: Mutex<Option<Value>> = Mutex::new(None);

pub(crate) fn remember_grove_config(body: &Value) {
    let Some(enabled) = body.get("grove_enabled").and_then(Value::as_bool) else { return };
    let shaped = json!({
        "grove_enabled": enabled,
        "domain_excluded": body.get("domain_excluded").filter(|v| !v.is_null()).cloned().unwrap_or(json!(false)),
        "notice_is_grace_period": body.get("notice_is_grace_period").filter(|v| !v.is_null()).cloned().unwrap_or(json!(true)),
        "notice_reminder_frequency": body.get("notice_reminder_frequency").cloned().unwrap_or(Value::Null),
    });
    if let Ok(mut slot) = GROVE_CONFIG.lock() {
        *slot = Some(shaped);
    }
}

pub fn grove_enabled_cached() -> bool {
    if !privacy_enabled() {
        return false;
    }
    let env_token = crate::runtime_env::var("CLAUDE_CODE_OAUTH_TOKEN").is_ok_and(|token| !token.is_empty());
    if !profile_scope() && !env_token {
        return false;
    }
    let Some(account) = account_field("accountUuid") else { return false };
    let cached = config::read_global_root().pointer(&format!("/groveConfigCache/{account}")).cloned();
    let Some(cached) = cached else {
        tokio::spawn(crate::startup_fetch::refresh_grove(false));
        return false;
    };
    let stamp = cached.get("timestamp").and_then(Value::as_i64).unwrap_or(0);
    if now_ms() - stamp > CACHE_TTL_MS {
        tokio::spawn(crate::startup_fetch::refresh_grove(false));
    }
    truthy(cached.get("grove_enabled"))
}

pub async fn grove_config() -> Option<Value> {
    if let Some(config) = GROVE_CONFIG.lock().ok().and_then(|slot| slot.clone()) {
        return Some(config);
    }
    let url = format!("{}/api/claude_code_grove", base_api_url());
    let response = send_refreshing(|token| {
        account_request(client().get(&url), token).timeout(Duration::from_millis(3000))
    })
    .await?;
    if !response.status().is_success() {
        return None;
    }
    let body: Value = response.json().await.ok()?;
    remember_grove_config(&body);
    GROVE_CONFIG.lock().ok().and_then(|slot| slot.clone())
}

pub async fn account_settings() -> Option<Value> {
    let url = format!("{}/api/oauth/account/settings", base_api_url());
    let response = send_refreshing(|token| {
        account_request(client().get(&url), token).timeout(Duration::from_millis(3000))
    })
    .await?;
    if !response.status().is_success() {
        return None;
    }
    let body: Value = response.json().await.ok()?;
    matches!(body.get("grove_enabled"), Some(Value::Null | Value::Bool(_))).then_some(body)
}

pub async fn set_grove_enabled(enabled: bool) {
    let url = format!("{}/api/oauth/account/settings", base_api_url());
    let body = json!({ "grove_enabled": enabled });
    send_refreshing(|token| {
        account_request(client().patch(&url), token)
            .header("content-type", "application/json")
            .header("anthropic-client-os", client_os())
            .json(&body)
    })
    .await;
}

pub async fn mark_grove_notice_viewed() {
    let url = format!("{}/api/oauth/account/grove_notice_viewed", base_api_url());
    send_refreshing(|token| {
        account_request(client().post(&url), token)
            .header("content-type", "application/json")
            .header("anthropic-client-os", client_os())
            .json(&json!({}))
    })
    .await;
}

pub const ACCOUNT_CHANGED: &str = "The signed-in account changed.";
pub const SAVE_FAILED: &str = "Couldn't save your choice. Please try again.";

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct HeldLogin {
    token: String,
    account: Option<String>,
}

fn held_login() -> Result<Option<HeldLogin>, ()> {
    if let Some(token) = crate::runtime_env::var("CLAUDE_CODE_OAUTH_TOKEN").ok().filter(|token| !token.is_empty()) {
        return Ok(Some(HeldLogin { token, account: None }));
    }
    let root = match crate::oauth::read_credentials_strict(crate::keychain::Inaccessible::FailureIfTransient) {
        crate::keychain::StrictRead::Present(root) => root,
        crate::keychain::StrictRead::Absent => return Ok(None),
        crate::keychain::StrictRead::Failed => {
            crate::skills::debug_log_at("ERROR", "Could not check the stored login: the credential store could not be read");
            return Err(());
        }
    };
    let oauth = root.get("claudeAiOauth");
    let text = |key: &str| oauth.and_then(|oauth| oauth.get(key)).and_then(Value::as_str).filter(|value| !value.is_empty()).map(str::to_string);
    Ok(text("accessToken").map(|token| HeldLogin { token, account: text("accountUuid") }))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LoginCheck {
    Same,
    Changed,
    Unconfirmed,
}

#[derive(Clone, Debug)]
pub struct OpenedLogin {
    token: Option<String>,
    held_account: Option<String>,
    account: Option<String>,
}

impl OpenedLogin {
    pub fn read() -> Option<OpenedLogin> {
        Some(OpenedLogin::of(held_login().ok()?, account_field("accountUuid")))
    }

    pub(crate) fn of(held: Option<HeldLogin>, config_account: Option<String>) -> OpenedLogin {
        let token = held.as_ref().map(|held| held.token.clone());
        let held_account = held.and_then(|held| held.account);
        let account = held_account.clone().or(config_account);
        OpenedLogin { token, held_account, account }
    }

    fn differs(&self, account: Option<&str>) -> bool {
        matches!((account, self.account.as_deref()), (Some(now), Some(opened)) if now != opened)
    }

    pub fn check(&self) -> LoginCheck {
        match held_login() {
            Err(()) => LoginCheck::Unconfirmed,
            Ok(held) => self.judge(held.as_ref(), || account_field("accountUuid"), subscriber()),
        }
    }

    fn judge(&self, held: Option<&HeldLogin>, config_account: impl FnOnce() -> Option<String>, subscriber: bool) -> LoginCheck {
        let token = held.map(|held| &held.token);
        if token != self.token.as_ref() && self.differs(held.and_then(|held| held.account.as_deref())) {
            return LoginCheck::Changed;
        }
        if let Some(held) = held {
            if Some(&held.token) == self.token.as_ref() || self.held_account.is_some() && held.account == self.held_account && subscriber {
                return LoginCheck::Same;
            }
        }
        let account = held.and_then(|held| held.account.clone()).or_else(config_account);
        if self.differs(account.as_deref()) || held.is_none() && account.is_none() {
            LoginCheck::Changed
        } else {
            LoginCheck::Unconfirmed
        }
    }
}

pub fn save_refusal(check: LoginCheck) -> (String, String) {
    let changed = if check == LoginCheck::Changed { ACCOUNT_CHANGED } else { "" };
    (format!("{SAVE_FAILED}\n{changed}"), format!("{changed} {SAVE_FAILED}").trim().to_string())
}

pub fn close_refusal(check: LoginCheck) -> String {
    if check == LoginCheck::Changed { format!("{ACCOUNT_CHANGED} {PRIVACY_REVIEW}") } else { PRIVACY_UNAVAILABLE.to_string() }
}

fn passes_offered() -> bool {
    account_field("organizationUuid").is_some() && subscriber() && profile_scope() && consumer_plan()
}

fn passes_cache_entry() -> Option<Value> {
    let org = account_field("organizationUuid")?;
    config::read_global_root().pointer(&format!("/passesEligibilityCache/{org}")).cloned()
}

pub fn passes_nudge_eligible() -> bool {
    if !passes_listed() {
        return false;
    }
    let root = crate::config::read_global_root();
    let seen = root.get("passesUpsellSeenCount").and_then(Value::as_u64).unwrap_or(0);
    let visited = root.get("hasVisitedPasses").and_then(Value::as_bool).unwrap_or(false);
    seen < 3 && !visited
}

pub fn passes_listed() -> bool {
    passes_offered() && passes_cache_entry().is_some_and(|entry| truthy(entry.get("eligible")))
}

fn reward(value: Option<&Value>) -> Option<(f64, String)> {
    let value = value?;
    let amount = value.get("amount_minor_units").and_then(Value::as_f64)?;
    let currency = value.get("currency").and_then(Value::as_str)?;
    (currency.len() == 3 && currency.chars().all(|ch| ch.is_ascii_alphabetic())).then(|| (amount, currency.to_string()))
}

pub fn passes_description() -> &'static str {
    if passes_cache_entry().and_then(|entry| reward(entry.get("referrer_reward"))).is_some() {
        "Share a free week of Claude Code with friends and earn usage credits"
    } else {
        "Share a free week of Claude Code with friends"
    }
}

pub struct Eligibility {
    pub eligible: bool,
    pub referral_link: Option<String>,
    pub campaign: String,
    pub reward: Option<String>,
}

pub fn passes_eligibility() -> Option<Eligibility> {
    if !passes_offered() {
        return None;
    }
    let Some(entry) = passes_cache_entry() else {
        tokio::spawn(crate::startup_fetch::refresh_passes(false));
        return None;
    };
    let fresh = entry
        .get("timestamp")
        .and_then(Value::as_f64)
        .is_some_and(|stamp| stamp.is_finite() && (now_ms() as f64 - stamp).abs() <= CACHE_TTL_MS as f64);
    if !fresh {
        tokio::spawn(crate::startup_fetch::refresh_passes(false));
    }
    let details = entry.get("referral_code_details").filter(|details| {
        details.get("campaign").is_some_and(Value::is_string) && details.get("code").is_some_and(Value::is_string)
    });
    let link = details
        .and_then(|details| details.get("referral_link"))
        .and_then(Value::as_str)
        .and_then(|link| reqwest::Url::parse(link).ok())
        .filter(|url| matches!(url.scheme(), "http" | "https"));
    let details = details.filter(|_| link.is_some());
    Some(Eligibility {
        eligible: truthy(entry.get("eligible")),
        referral_link: link.map(|url| url.to_string()),
        campaign: details
            .and_then(|details| details.get("campaign"))
            .and_then(Value::as_str)
            .unwrap_or(PASSES_CAMPAIGN)
            .to_string(),
        reward: reward(entry.get("referrer_reward")).map(|(amount, currency)| money(amount, &currency)),
    })
}

pub async fn referral_redemptions(campaign: &str) -> Result<Value, String> {
    let token = token().ok_or_else(|| "not signed in".to_string())?;
    let org = account_field("organizationUuid").ok_or_else(|| "no organization".to_string())?;
    let response = client()
        .get(format!("{}/api/oauth/organizations/{org}/referral/redemptions", base_api_url()))
        .query(&[("campaign", campaign)])
        .header("accept", ACCEPT)
        .header("accept-encoding", ACCEPT_ENCODING)
        .header("connection", "close")
        .header("content-type", "application/json")
        .header("user-agent", format!("claude-cli/{VERSION} (external, cli)"))
        .header("authorization", format!("Bearer {token}"))
        .header("anthropic-version", "2023-06-01")
        .header("anthropic-client-platform", "claude_code_cli")
        .header("x-organization-uuid", &org)
        .timeout(Duration::from_millis(10_000))
        .send()
        .await
        .map_err(|error| error.to_string())?;
    if !response.status().is_success() {
        return Err(format!("Referral redemptions unavailable: HTTP {}", response.status().as_u16()));
    }
    response.json().await.map_err(|error| error.to_string())
}

pub fn mark_passes_visited() {
    if config::read_global_root().get("hasVisitedPasses").is_some_and(|v| truthy(Some(v))) {
        return;
    }
    let remaining = passes_cache_entry().and_then(|entry| entry.get("remaining_passes").filter(|v| v.is_number()).cloned());
    let _ = config::transact_global(|root| {
        let Some(object) = root.as_object_mut() else { return Ok(()) };
        object.insert("hasVisitedPasses".into(), Value::Bool(true));
        if let Some(remaining) = remaining {
            object.insert("passesLastSeenRemaining".into(), remaining);
        }
        Ok(())
    });
}

pub fn money(minor: f64, currency: &str) -> String {
    money_as(minor, currency, MoneyStyle::Fit)
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum MoneyStyle {
    Precise,
    Whole,
    Fit,
}

pub fn currency_prefix(currency: &str) -> String {
    let code = currency.to_uppercase();
    match code.as_str() {
        "USD" => "$".to_string(),
        "EUR" => "\u{20ac}".to_string(),
        "GBP" => "\u{a3}".to_string(),
        "JPY" => "\u{a5}".to_string(),
        "BRL" => "R$".to_string(),
        "CAD" => "CA$".to_string(),
        "AUD" => "A$".to_string(),
        "NZD" => "NZ$".to_string(),
        "SGD" => "S$".to_string(),
        _ => format!("{code} "),
    }
}

pub fn money_as(minor: f64, currency: &str, style: MoneyStyle) -> String {
    let code = currency.to_uppercase();
    let symbol = currency_prefix(&code);
    if matches!(code.as_str(), "JPY" | "KRW" | "VND") {
        return format!("{symbol}{}", grouped(minor.round() as i64));
    }
    let major = minor / 100.0;
    if style == MoneyStyle::Whole || (style == MoneyStyle::Fit && major.fract() == 0.0) {
        return format!("{symbol}{}", grouped(major.round() as i64));
    }
    let cents = (major * 100.0).round() as i64;
    let sign = if cents < 0 { "-" } else { "" };
    format!("{symbol}{sign}{}.{:02}", grouped((cents / 100).abs()), (cents % 100).abs())
}

fn grouped(value: i64) -> String {
    let digits = value.unsigned_abs().to_string();
    let mut out = String::new();
    for (index, ch) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index) % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    if value < 0 { format!("-{out}") } else { out }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn held(token: &str, account: Option<&str>) -> HeldLogin {
        HeldLogin { token: token.to_string(), account: account.map(str::to_string) }
    }

    #[test]
    fn the_privacy_dialog_tells_a_changed_sign_in_from_its_own() {
        let opened = OpenedLogin::of(Some(held("t1", Some("acct-a"))), Some("acct-config".into()));
        let none = || None;
        assert_eq!(opened.judge(Some(&held("t1", Some("acct-a"))), none, false), LoginCheck::Same);
        assert_eq!(opened.judge(Some(&held("t2", Some("acct-b"))), none, true), LoginCheck::Changed);
        assert_eq!(opened.judge(Some(&held("t2", Some("acct-a"))), none, true), LoginCheck::Same);
        assert_eq!(opened.judge(Some(&held("t2", Some("acct-a"))), none, false), LoginCheck::Unconfirmed);
        assert_eq!(opened.judge(None, none, true), LoginCheck::Changed);
        assert_eq!(opened.judge(None, || Some("acct-a".into()), true), LoginCheck::Unconfirmed);
        assert_eq!(opened.judge(None, || Some("acct-b".into()), true), LoginCheck::Changed);
        let unnamed = OpenedLogin::of(Some(held("t1", None)), Some("acct-c".into()));
        assert_eq!(unnamed.judge(Some(&held("t2", None)), || Some("acct-d".into()), true), LoginCheck::Changed);
        assert_eq!(unnamed.judge(Some(&held("t2", None)), || Some("acct-c".into()), true), LoginCheck::Unconfirmed);

        assert_eq!(
            save_refusal(LoginCheck::Changed),
            (
                "Couldn't save your choice. Please try again.\nThe signed-in account changed.".to_string(),
                "The signed-in account changed. Couldn't save your choice. Please try again.".to_string(),
            )
        );
        assert_eq!(save_refusal(LoginCheck::Unconfirmed).1, SAVE_FAILED);
        assert_eq!(
            close_refusal(LoginCheck::Changed),
            "The signed-in account changed. Review and manage your privacy settings at https://claude.ai/settings/data-privacy-controls"
        );
        assert_eq!(close_refusal(LoginCheck::Unconfirmed), PRIVACY_UNAVAILABLE);
    }
}
