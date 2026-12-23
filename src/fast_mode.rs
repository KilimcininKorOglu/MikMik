use std::collections::BTreeSet;
use std::sync::{Mutex, MutexGuard};
use std::time::Duration;

use serde_json::Value;

use crate::config;

pub const BETA: &str = "fast-mode-2026-02-01";
pub const PREFETCH_WAIT: Duration = Duration::from_millis(8000);
pub const GLYPH: &str = "\u{21af}";
pub const UNCHANGED: &str = "Fast mode unchanged (cancelled)";
pub const DOCS_URL: &str = "https://code.claude.com/docs/en/fast-mode";
pub const HINT_FOR: Duration = Duration::from_millis(5000);

const PREFETCH_WINDOW_MS: i64 = 30_000;
const FETCH_TIMEOUT: Duration = Duration::from_millis(10_000);
pub const SHORT_RETRY_MS: u64 = 20_000;
const DEFAULT_COOLDOWN_MS: u64 = 1_800_000;
const MIN_COOLDOWN_MS: u64 = 600_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OrgReason {
    Free,
    Preference,
    ExtraUsageDisabled,
    NetworkError,
    Unknown,
}

impl OrgReason {
    fn parse(reason: Option<&str>) -> Self {
        match reason {
            None => Self::Preference,
            Some("free") => Self::Free,
            Some("preference") => Self::Preference,
            Some("extra_usage_disabled") => Self::ExtraUsageDisabled,
            Some("network_error") => Self::NetworkError,
            Some(_) => Self::Unknown,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Free => "free",
            Self::Preference => "preference",
            Self::ExtraUsageDisabled => "extra_usage_disabled",
            Self::NetworkError => "network_error",
            Self::Unknown => "unknown",
        }
    }

    fn transient(self) -> bool {
        matches!(self, Self::NetworkError | Self::Unknown)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Org {
    Pending,
    Enabled,
    Disabled { reason: OrgReason, server: bool },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Unavailable {
    NotFirstParty,
    DisabledByEnv,
    ModelNotAllowed,
    SdkOptInRequired,
    Pending,
    Org(OrgReason),
}

impl Unavailable {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NotFirstParty => "not_first_party",
            Self::DisabledByEnv => "disabled_by_env",
            Self::ModelNotAllowed => "model_not_allowed",
            Self::SdkOptInRequired => "sdk_opt_in_required",
            Self::Pending => "pending",
            Self::Org(reason) => reason.as_str(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CooldownReason {
    Overloaded,
    RateLimit,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Cooldown {
    pub reset_at_ms: i64,
    pub reason: CooldownReason,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Ask {
    pub session_opt_in: bool,
    pub session_only: bool,
}

struct Store {
    org: Org,
    cooldown: Option<Cooldown>,
    rejected: BTreeSet<String>,
    ever_rejected: BTreeSet<String>,
    last_prefetch_ms: i64,
    session: bool,
    flag_override: Option<bool>,
    latched: BTreeSet<String>,
    print: bool,
    hint_since: Option<std::time::Instant>,
    notice: Option<Notice>,
    model: String,
    credits_noticed: bool,
    stream_notice: Option<String>,
}

static STORE: Mutex<Store> = Mutex::new(Store {
    org: Org::Pending,
    cooldown: None,
    rejected: BTreeSet::new(),
    ever_rejected: BTreeSet::new(),
    last_prefetch_ms: 0,
    session: false,
    flag_override: None,
    latched: BTreeSet::new(),
    print: false,
    hint_since: None,
    notice: None,
    model: String::new(),
    credits_noticed: false,
    stream_notice: None,
});

static PREFETCH: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn store() -> MutexGuard<'static, Store> {
    STORE.lock().unwrap_or_else(|poison| poison.into_inner())
}

use crate::util::now_ms_i64 as now_ms;

fn capability() -> Option<&'static str> {
    match crate::tips::provider() {
        "firstParty" => Some("fast_mode"),
        "vertex" => Some("vertex_fast_mode"),
        _ => None,
    }
}

pub fn available() -> bool {
    capability().is_some() && !crate::env_registry::env_bool("CLAUDE_CODE_DISABLE_FAST_MODE")
}

fn skip_org_check() -> bool {
    crate::tips::provider() != "firstParty" || crate::env_registry::env_bool("CLAUDE_CODE_SKIP_FAST_MODE_ORG_CHECK")
}

/// The model that fast mode moves to: the default Opus, or the newest one before
/// it that has fast mode.
fn fallback_model() -> String {
    if crate::tips::provider() == "vertex" {
        return "claude-fable-5-2".to_string();
    }
    let opus = crate::model::family_default("opus");
    if model_supports(&opus) {
        return opus;
    }
    let key = crate::model_catalog::key_for(&crate::model::rules_id(&opus)).unwrap_or_default();
    crate::model_catalog::older_in_tier(key, "opus", true)
        .into_iter()
        .filter_map(crate::model_catalog::by_key)
        .map(|entry| entry.id.to_string())
        .find(|older| model_supports(older))
        .unwrap_or(opus)
}

/// `fallback_model` with the context window that `model` asks for.
fn fallback_like(model: &str) -> String {
    let fallback = fallback_model();
    if model.ends_with("[1m]") && !fallback.ends_with("[1m]") {
        format!("{fallback}[1m]")
    } else {
        fallback
    }
}

fn region_model() -> String {
    let current = store().model.clone();
    let model = if model_supports(&current) { current } else { fallback_model() };
    crate::model::canonical(&model)
}

fn region_without_tier() -> bool {
    crate::tips::provider() == "vertex"
        && !matches!(crate::api::lane::vertex_region_for(&region_model()).as_str(), "global" | "us" | "eu")
}

fn cached_enabled() -> bool {
    config::read_global_root().get("penguinModeOrgEnabled") == Some(&Value::Bool(true))
}

fn penguins_off() -> Option<String> {
    match config::growthbook_feature("tengu_penguins_off") {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) => Some(text),
        Some(other) => Some(other.to_string()),
    }
}

fn source_bool(source: &str, key: &str) -> Option<bool> {
    config::setting_by_source(key)
        .into_iter()
        .rev()
        .find(|(name, _)| name == source)
        .and_then(|(_, value)| value.as_bool())
}

fn merged_true(key: &str) -> bool {
    config::setting_by_source(key).pop().is_some_and(|(_, value)| value == Value::Bool(true))
}

fn flag_fast() -> bool {
    let overridden = store().flag_override;
    overridden.unwrap_or_else(|| source_bool("flagSettings", "fastMode") == Some(true))
}

fn settings_on() -> bool {
    if !merged_true("fastMode") {
        return false;
    }
    if !merged_true("fastModePerSessionOptIn") {
        return true;
    }
    if source_bool("policySettings", "fastModePerSessionOptIn") == Some(true) {
        return false;
    }
    flag_fast()
}

fn vscode_client() -> bool {
    crate::runtime_env::var("CLAUDE_CODE_ENTRYPOINT").as_deref() == Ok("claude-vscode")
}

pub fn unavailable_reason(ask: Ask) -> Option<Unavailable> {
    if !available() {
        return Some(if capability().is_some() {
            Unavailable::DisabledByEnv
        } else {
            Unavailable::NotFirstParty
        });
    }
    if penguins_off().is_some() {
        return Some(Unavailable::Org(OrgReason::Unknown));
    }
    if region_without_tier() {
        return Some(Unavailable::DisabledByEnv);
    }
    if !crate::model::access::allowed(&fallback_model()) {
        let current = store().model.clone();
        if !(model_supports(&current) && crate::model::access::allowed(&current)) {
            return Some(Unavailable::ModelNotAllowed);
        }
    }
    let opted_in = ask.session_opt_in || flag_fast();
    if source_bool("policySettings", "fastMode") == Some(false) {
        return Some(Unavailable::Org(OrgReason::Preference));
    }
    if (ask.session_opt_in || ask.session_only) && source_bool("policySettings", "fastModePerSessionOptIn") == Some(true) {
        return Some(Unavailable::Org(OrgReason::Preference));
    }
    let (print, org) = {
        let store = store();
        (store.print, store.org)
    };
    if print && !vscode_client() && !opted_in {
        return Some(Unavailable::SdkOptInRequired);
    }
    let skip = skip_org_check();
    if org == Org::Pending && !skip && !opted_in {
        return Some(Unavailable::Pending);
    }
    if let Org::Disabled { reason, server } = org {
        if !skip || server {
            if reason.transient() && (crate::env_registry::env_bool("CLAUDE_CODE_SKIP_FAST_MODE_NETWORK_ERRORS") || opted_in) {
                return None;
            }
            return Some(Unavailable::Org(reason));
        }
    }
    None
}

fn credits_required() -> String {
    const LEAD: &str = "Fast mode requires usage credits";
    if crate::usage_credits::enabled() {
        format!("{LEAD} \u{b7} /usage-credits to turn them on")
    } else {
        LEAD.to_string()
    }
}

pub fn reason_text(reason: Unavailable) -> String {
    match reason {
        Unavailable::NotFirstParty => "Fast mode is not available on this provider".into(),
        Unavailable::DisabledByEnv => if available() {
            format!(
                "Fast mode needs Vertex region global, us or eu \u{b7} set {} to one of them and restart",
                crate::api::lane::vertex_region_var(&region_model())
            )
        } else {
            "Fast mode is not available".into()
        },
        Unavailable::ModelNotAllowed => format!("{} is not in your organization's allowed models", model_display()),
        Unavailable::SdkOptInRequired => "Fast mode is not available in the Agent SDK".into(),
        Unavailable::Pending => "Checking fast mode availability".into(),
        Unavailable::Org(OrgReason::Unknown) => penguins_off().unwrap_or_else(|| "Fast mode is currently unavailable".into()),
        Unavailable::Org(OrgReason::Free) => if crate::oauth::load().is_some() {
            "Fast mode requires a paid subscription".into()
        } else {
            "Fast mode unavailable during evaluation. Please purchase credits.".into()
        },
        Unavailable::Org(OrgReason::Preference) => "Fast mode has been disabled by your organization".into(),
        Unavailable::Org(OrgReason::ExtraUsageDisabled) => credits_required(),
        Unavailable::Org(OrgReason::NetworkError) => "Fast mode unavailable due to network connectivity issues".into(),
    }
}

pub fn unavailable_text(ask: Ask) -> Option<String> {
    unavailable_reason(ask).map(reason_text)
}

pub fn allowed() -> bool {
    available() && unavailable_reason(Ask::default()).is_none()
}

pub fn model_supports(model: &str) -> bool {
    let Some(capability) = capability().filter(|_| available()) else {
        return false;
    };
    let known = crate::model::has_capability(model, capability);
    if crate::tips::provider() != "firstParty" {
        return known == Some(true);
    }
    if let Some(capable) = known {
        return capable;
    }
    let id = crate::model::canonical(model);
    id.contains("opus-5")
}

pub fn model_display() -> String {
    crate::model::display(&fallback_model()).unwrap_or_else(|| "Opus".to_string())
}

pub fn label_for(current: &str) -> String {
    if model_supports(current) {
        crate::model::display(current).unwrap_or_else(model_display)
    } else {
        model_display()
    }
}

pub fn session_label() -> String {
    let current = store().model.clone();
    label_for(&current)
}

fn priced_model(current: &str) -> String {
    if model_supports(current) {
        crate::model::canonical(current)
    } else {
        crate::model::canonical(&fallback_model())
    }
}

fn dollars(amount: f64) -> String {
    if amount.fract() == 0.0 {
        format!("${}", amount as i64)
    } else {
        format!("${amount:.2}")
    }
}

type Rates = (f64, f64, f64, f64);
const OPUS_5_5_RATES: Rates = (8.0, 40.0, 0.4, 10.0);
const OPUS_5_RATES: Rates = (10.0, 50.0, 1.0, 12.5);
const OPUS_4_6_RATES: Rates = (30.0, 150.0, 3.0, 37.5);
const FABLE_5_2_RATES: Rates = (16.0, 80.0, 0.4, 20.0);

pub fn tier_rates(id: &str) -> Option<Rates> {
    match crate::model::rules_id(id).as_str() {
        "claude-fable-5-2" => Some(FABLE_5_2_RATES),
        "claude-opus-5-5" | "claude-opus-5-6" => Some(OPUS_5_5_RATES),
        "claude-opus-4-8" | "claude-opus-5" => Some(OPUS_5_RATES),
        "claude-opus-4-6" | "claude-opus-4-7" => Some(OPUS_4_6_RATES),
        _ => None,
    }
}

pub fn price_text(current: &str) -> String {
    let id = priced_model(current);
    let (input, output, _, _) = if available() {
        tier_rates(&id).unwrap_or(OPUS_4_6_RATES)
    } else {
        crate::model::rates(&id)
    };
    format!("{}/{} per Mtok", dollars(input), dollars(output))
}

fn model_key(model: &str) -> String {
    crate::model::canonical(&crate::agent::resolve_model_alias(model))
}

pub fn promotion(current: &str) -> Option<Option<String>> {
    if model_supports(current) {
        return None;
    }
    let configured = config::setting_by_source("model")
        .pop()
        .and_then(|(_, value)| value.as_str().map(str::to_string))
        .unwrap_or_else(crate::agent::default_model);
    let default = crate::agent::default_model();
    let target = if model_supports(&default) { default } else { fallback_like(&default) };
    if crate::model::same_model(&configured, &target) {
        Some(None)
    } else {
        Some(Some(target))
    }
}

/// The model a new session starts on. With fast mode on, a session that asks for
/// no version of Opus starts on the newest one that has fast mode.
pub(crate) fn starting_model(model: String, requested: Option<&str>, print: bool) -> String {
    store().print = print;
    seed();
    let by_name = requested.is_none_or(|name| matches!(name.trim().to_ascii_lowercase().trim_end_matches("[1m]"), "opus" | "default"));
    let opus = crate::model::info(&crate::model::rules_id(&model)).is_some_and(|row| row.family == "opus");
    if !by_name || !opus || crate::model::env_model("opus").is_some() || crate::bg_rv::background_session() || !starts_on() {
        return model;
    }
    let fast = fallback_like(&model);
    if !model_supports(&model) && model_supports(&fast) && crate::model::access::allowed(&fast) {
        fast
    } else {
        model
    }
}

fn starts_on() -> bool {
    available() && allowed() && settings_on()
}

pub fn start(model: &str, print: bool) {
    store().print = print;
    store().model = model.to_string();
    seed();
    let on = initial(model);
    store().session = on;
}

fn initial(model: &str) -> bool {
    starts_on() && model_supports(model)
}

pub fn session_on() -> bool {
    store().session
}

pub fn set_session(on: bool) {
    store().session = on;
}

fn effective_mode(wanted: bool, permitted: bool, rejected: bool) -> bool {
    wanted && permitted && !rejected
}

pub(crate) fn active(model: &str) -> bool {
    effective_mode(session_on(), allowed() && model_supports(model), rejected(model))
}

pub fn model_switched(model: &str) -> &'static str {
    store().model = model.to_string();
    let (was, now) = if available() {
        let was = session_on();
        let now = effective_mode(was || settings_on(), allowed() && model_supports(model), rejected(model));
        clear_cooldown();
        store().session = now;
        (was, now)
    } else {
        (false, false)
    };
    let credits = draws_from_credits(model, now, crate::oauth::claude_ai_inference_session(), crate::fable_consent::billing(model), one_m_included());
    switch_suffix(available() && now, credits, available() && was && !now, model_supports(model))
}

fn switch_suffix(on: bool, credits: bool, off: bool, supported: bool) -> &'static str {
    match (on, credits, off, supported) {
        (true, true, ..) => " \u{b7} Fast mode ON \u{b7} Draws from usage credits",
        (true, false, ..) => " \u{b7} Fast mode ON",
        (false, true, true, true) => " \u{b7} Draws from usage credits \u{b7} Fast mode OFF (/fast turns it on)",
        (false, true, true, false) => " \u{b7} Draws from usage credits \u{b7} Fast mode OFF",
        (false, true, false, _) => " \u{b7} Draws from usage credits",
        (false, false, true, true) => " \u{b7} Fast mode OFF (/fast turns it on)",
        (false, false, true, false) => " \u{b7} Fast mode OFF",
        (false, false, false, _) => "",
    }
}

fn one_m_included() -> bool {
    crate::tips::provider() == "firstParty"
        && !crate::env_registry::env_bool("CLAUDE_CODE_DISABLE_1M_CONTEXT")
        && crate::oauth::load().is_some_and(|stored| stored.subscription_type.is_some())
}

fn draws_from_credits(model: &str, fast_now: bool, subscriber: bool, billing: crate::fable_consent::Billing, one_m: bool) -> bool {
    use crate::fable_consent::Billing;
    if !subscriber {
        return false;
    }
    if fast_now && model_supports(model) {
        return true;
    }
    if matches!(billing, Billing::AdminBilled | Billing::NeedsConsent | Billing::NeedsCredits | Billing::OutOfCredits | Billing::Consented) {
        return true;
    }
    let lower = model.to_lowercase();
    if !lower.contains("[1m]") || crate::env_registry::env_bool("CLAUDE_CODE_DISABLE_1M_CONTEXT") {
        return false;
    }
    if (lower.contains("opus") || lower.contains("fable")) && one_m {
        return false;
    }
    lower.contains("opus-4-6") || lower.contains("sonnet-4-6")
}

fn seed() {
    if !available() {
        return;
    }
    let guess = if skip_org_check() || cached_enabled() {
        Org::Enabled
    } else {
        Org::Disabled { reason: OrgReason::Unknown, server: false }
    };
    let mut store = store();
    if store.org == Org::Pending {
        store.org = guess;
    }
}

pub fn org() -> Org {
    store().org
}

fn server_disabled() -> bool {
    matches!(store().org, Org::Disabled { server: true, .. })
}

fn set_org(next: Org) {
    let cached = cached_enabled();
    let previous = std::mem::replace(&mut store().org, next);
    if next == Org::Pending {
        return;
    }
    let was = if previous == Org::Pending { cached } else { previous == Org::Enabled };
    let now = next == Org::Enabled;
    let reason_changed = matches!((previous, next), (Org::Disabled { reason: a, .. }, Org::Disabled { reason: b, .. }) if a != b);
    if was == now && !reason_changed {
        return;
    }
    if now {
        notify("Fast mode is now available \u{b7} /fast to turn on".into(), NoticeColor::FastMode);
    } else if session_on() && server_disabled() {
        if let Some(text) = unavailable_text(Ask::default()) {
            store().session = false;
            notify(text, NoticeColor::Warning);
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NoticeColor {
    FastMode,
    Warning,
    Error,
}

#[derive(Clone, Debug)]
pub struct Notice {
    pub text: String,
    pub color: NoticeColor,
    pub at: std::time::Instant,
}

const NOTICE_FOR: Duration = Duration::from_millis(8000);

fn notify(text: String, color: NoticeColor) {
    if !store().print {
        store().notice = Some(Notice { text, color, at: std::time::Instant::now() });
    }
}

pub fn notice() -> Option<Notice> {
    store().notice.clone().filter(|notice| notice.at.elapsed() < NOTICE_FOR)
}

pub fn take_stream_notice(session_id: &str) -> Option<serde_json::Value> {
    let text = store().stream_notice.take()?;
    Some(serde_json::json!({
        "type": "system",
        "subtype": "notification",
        "key": "fast-mode-overage-rejected",
        "text": text,
        "priority": "immediate",
        "color": "error",
        "session_id": session_id,
        "uuid": uuid::Uuid::new_v4().to_string(),
    }))
}

fn overage_refused(reason: &str) {
    let notice = if credits_exhausted(reason) {
        !std::mem::replace(&mut store().credits_noticed, true)
    } else {
        org_turned_off(OrgReason::ExtraUsageDisabled);
        true
    };
    store().session = false;
    if !notice {
        crate::skills::debug_log_line("Fast mode credits rejection already surfaced this turn, suppressing repeat");
        return;
    }
    let text = overage_text(reason);
    if credits_exhausted(reason) && store().print {
        store().stream_notice = Some(text.clone());
    }
    notify(text, NoticeColor::Error);
}

pub fn cooldown() -> Option<Cooldown> {
    let (expired, on) = {
        let mut store = store();
        let expired = store.cooldown.is_some_and(|cooldown| now_ms() >= cooldown.reset_at_ms);
        if expired {
            store.cooldown = None;
        }
        (expired, store.session)
    };
    if expired && available() && on {
        notify("Fast limit reset \u{b7} now using fast mode".into(), NoticeColor::FastMode);
    }
    store().cooldown
}

pub fn cooling_down() -> bool {
    cooldown().is_some()
}

fn enter_cooldown(reset_at_ms: i64, reason: CooldownReason) {
    if !available() {
        return;
    }
    store().cooldown = Some(Cooldown { reset_at_ms, reason });
    if session_on() {
        let left = duration_text(reset_at_ms - now_ms());
        notify(
            match reason {
                CooldownReason::Overloaded => format!("Fast mode overloaded and is temporarily unavailable \u{b7} resets in {left}"),
                CooldownReason::RateLimit => format!("Fast limit reached and temporarily disabled \u{b7} resets in {left}"),
            },
            NoticeColor::Warning,
        );
    }
}

pub fn clear_cooldown() {
    store().cooldown = None;
}

fn reject_model(model: &str) {
    let key = model_key(model);
    let fresh = {
        let mut store = store();
        store.ever_rejected.insert(key.clone());
        store.rejected.insert(key)
    };
    if fresh {
        let shown = crate::model::display(model).unwrap_or_else(|| model.to_string());
        notify(format!("Using standard speed on {shown} \u{b7} fast mode wasn't available"), NoticeColor::Warning);
    }
}

fn overage_text(reason: &str) -> String {
    match reason {
        "out_of_credits" => "Fast mode disabled \u{b7} Out of usage credits".into(),
        "org_level_disabled" | "org_service_level_disabled" => "Fast mode disabled \u{b7} Usage credits turned off by your organization".into(),
        "org_level_disabled_until" | "org_spend_cap_reached" => "Fast mode disabled \u{b7} usage credit limit reached".into(),
        "member_level_disabled" => "Fast mode disabled \u{b7} Usage credits turned off for your account".into(),
        "seat_tier_level_disabled" | "seat_tier_zero_credit_limit" | "member_zero_credit_limit" => "Fast mode disabled \u{b7} Usage credits aren't available for your plan".into(),
        "overage_not_provisioned" | "no_limits_configured" => credits_required(),
        _ => "Fast mode disabled \u{b7} Usage credits aren't available".into(),
    }
}

fn credits_exhausted(reason: &str) -> bool {
    matches!(reason, "org_level_disabled_until" | "org_spend_cap_reached" | "out_of_credits")
}

pub fn rearm_turn_notices() {
    store().credits_noticed = false;
}

pub fn clear_rejected() {
    store().rejected.clear();
}

pub fn rejected(model: &str) -> bool {
    store().rejected.contains(&model_key(model))
}

pub(crate) fn ever_rejected(model: &str) -> bool {
    let key = model_key(model);
    let store = store();
    store.rejected.contains(&key) || store.ever_rejected.contains(&key)
}

fn org_turned_off(reason: OrgReason) {
    set_org(Org::Disabled { reason, server: true });
    config::set_user_path(&["fastMode"], None);
    let _ = config::transact_global(|root| {
        if let Some(object) = root.as_object_mut() {
            if object.get("penguinModeOrgEnabled") != Some(&Value::Bool(false)) {
                object.insert("penguinModeOrgEnabled".into(), Value::Bool(false));
            }
        }
        Ok(())
    });
}

pub struct Attempts {
    pub fast: bool,
    pub beta: bool,
}

pub enum Retry {
    Unhandled,
    Standard,
    Wait(u64),
}

impl Attempts {
    pub fn begin(model: &str, conversation: bool, session: &str) -> Self {
        let wants = conversation && session_on();
        let eligible = available() && allowed() && model_supports(model) && wants && !rejected(model);
        let fast = eligible && !cooling_down();
        let mut store = store();
        if fast {
            store.latched.insert(session.to_string());
        }
        let beta = available() && store.latched.contains(session);
        Attempts { fast, beta }
    }

    pub fn speed(&self, model: &str) -> bool {
        self.fast && available() && allowed() && !cooling_down() && model_supports(model) && !rejected(model)
    }

    fn went_fast(&self) -> bool {
        self.fast && available() && !cooling_down()
    }

    pub fn after_error(&mut self, model: &str, status: u16, overloaded: bool, message: &str, overage_reason: Option<&str>, retry_after: Option<&str>) -> Retry {
        if !self.went_fast() {
            return Retry::Unhandled;
        }
        if status == 429 || overloaded {
            if let Some(reason) = overage_reason {
                overage_refused(reason);
                self.fast = false;
                return Retry::Standard;
            }
            let retry_ms = retry_after.and_then(retry_after_ms);
            if let Some(ms) = retry_ms.filter(|ms| *ms < SHORT_RETRY_MS) {
                return Retry::Wait(ms);
            }
            let pause = retry_ms.unwrap_or(DEFAULT_COOLDOWN_MS).max(MIN_COOLDOWN_MS);
            let reason = if overloaded { CooldownReason::Overloaded } else { CooldownReason::RateLimit };
            enter_cooldown(now_ms() + pause as i64, reason);
            self.fast = false;
            return Retry::Standard;
        }
        if status == 400 && refuses_speed(message, model) && ever_rejected(model) {
            reject_model(model);
            self.fast = false;
            return Retry::Standard;
        }
        if status == 400 && message.contains("Fast mode is not enabled") {
            if !matches!(org(), Org::Disabled { server: true, reason } if !reason.transient()) {
                org_turned_off(OrgReason::Preference);
            }
            self.fast = false;
            return Retry::Standard;
        }
        Retry::Unhandled
    }

    pub fn place_beta(&self, betas: &mut Vec<String>) {
        if !self.beta || betas.iter().any(|beta| beta == BETA) {
            return;
        }
        let at = betas
            .iter()
            .position(|beta| {
                matches!(beta.as_str(), "afk-mode-2026-01-31" | "extended-cache-ttl-2025-04-11" | "cache-diagnosis-2026-04-07")
                    || beta == crate::compact::CONTEXT_HINT_BETA
            })
            .unwrap_or(betas.len());
        betas.insert(at, BETA.to_string());
    }
}

pub(crate) fn refuses_speed(message: &str, model: &str) -> bool {
    let Some(start) = message.find('\'') else { return false };
    let rest = &message[start + 1..];
    let Some(end) = rest.find('\'') else { return false };
    rest[end + 1..].starts_with(" does not support the `speed` parameter") && model_key(&rest[..end]) == model_key(model)
}

pub fn place_speed(body: &mut Value) {
    let Some(map) = body.as_object_mut() else { return };
    let at = map
        .keys()
        .position(|key| key == "diagnostics")
        .or_else(|| map.keys().position(|key| key == "stream"))
        .unwrap_or(map.len());
    map.shift_insert(at, "speed".into(), Value::String("fast".into()));
}

fn retry_after_ms(value: &str) -> Option<u64> {
    let value = value.trim_start();
    let (sign, digits) = match value.strip_prefix('-') {
        Some(rest) => (-1i64, rest),
        None => (1, value.strip_prefix('+').unwrap_or(value)),
    };
    let end = digits.find(|ch: char| !ch.is_ascii_digit()).unwrap_or(digits.len());
    let seconds: i64 = digits[..end].parse().ok()?;
    Some((sign * seconds * 1000).max(0) as u64)
}

fn usable_key(key: Option<&str>) -> Option<String> {
    let key = key?;
    let anthropic_format = {
        let key = key.trim();
        key.starts_with("sk-ant-")
            || (key.len() == 89 && key.starts_with("sk-") && key[3..].chars().all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '-'))
    };
    (crate::cloud::first_party_base_url() || anthropic_format).then(|| key.to_string())
}

pub async fn prefetch_bounded(session: &crate::startup_fetch::Session) {
    let _ = tokio::time::timeout(PREFETCH_WAIT, prefetch(session)).await;
}

pub async fn prefetch(session: &crate::startup_fetch::Session) {
    seed();
    if config::essential_traffic_only() || !available() {
        return;
    }
    if skip_org_check() {
        if !server_disabled() {
            set_org(Org::Enabled);
        }
        return;
    }
    let _inflight = PREFETCH.lock().await;
    let signed_in = || crate::oauth::load().filter(|stored| session.claude_ai && stored.scopes.iter().any(|scope| scope == "user:profile"));
    let oauth = signed_in();
    let key = usable_key(session.api_key.as_deref());
    if oauth.is_none() && key.is_none() {
        if server_disabled() {
            return;
        }
        let unusable_key = session.api_key.is_some();
        let session_token = crate::runtime_env::var("CLAUDE_CODE_SESSION_ACCESS_TOKEN").is_ok_and(|token| !token.is_empty());
        set_org(if cached_enabled() {
            Org::Enabled
        } else {
            let reason = if session_token || unusable_key { OrgReason::Unknown } else { OrgReason::Preference };
            Org::Disabled { reason, server: false }
        });
        return;
    }
    {
        let mut store = store();
        let now = now_ms();
        if now - store.last_prefetch_ms < PREFETCH_WINDOW_MS {
            return;
        }
        store.last_prefetch_ms = now;
    }
    let mut answer = fetch(oauth.as_ref().map(|stored| stored.access_token.as_str()), key.as_deref()).await;
    if let (Err(Refusal::Token), Some(failed)) = (&answer, &oauth) {
        crate::oauth::recover_refused(&failed.access_token).await;
        let oauth = signed_in();
        answer = fetch(oauth.as_ref().map(|stored| stored.access_token.as_str()), key.as_deref()).await;
    }
    match answer {
        Ok(answer) => {
            let enabled = answer.get("enabled").and_then(Value::as_bool).unwrap_or(false);
            let before = match org() {
                Org::Pending => config::read_global_root().get("penguinModeOrgEnabled").and_then(Value::as_bool),
                status => Some(status == Org::Enabled),
            };
            set_org(if enabled {
                Org::Enabled
            } else {
                Org::Disabled {
                    reason: OrgReason::parse(answer.get("disabled_reason").and_then(Value::as_str)),
                    server: true,
                }
            });
            if before != Some(enabled) {
                if !enabled {
                    config::set_user_path(&["fastMode"], None);
                }
                let _ = config::transact_global(|root| {
                    if let Some(object) = root.as_object_mut() {
                        object.insert("penguinModeOrgEnabled".into(), Value::Bool(enabled));
                    }
                    Ok(())
                });
            }
        }
        Err(_) => {
            if !server_disabled() {
                set_org(if cached_enabled() {
                    Org::Enabled
                } else {
                    Org::Disabled { reason: OrgReason::NetworkError, server: false }
                });
            }
        }
    }
}

enum Refusal {
    Token,
    Other,
}

async fn fetch(token: Option<&str>, key: Option<&str>) -> Result<Value, Refusal> {
    let client = crate::startup_fetch::client(FETCH_TIMEOUT).ok_or(Refusal::Other)?;
    let mut request = client
        .get(format!("{}/api/claude_code_penguin_mode", crate::startup_fetch::base_api_url()))
        .header("accept", crate::startup_fetch::ACCEPT)
        .header("user-agent", format!("claude-code/{}", config::VERSION))
        .header("accept-encoding", crate::startup_fetch::ACCEPT_ENCODING)
        .header("connection", "close");
    request = match (token, key) {
        (Some(token), _) => request
            .header("authorization", format!("Bearer {token}"))
            .header("anthropic-beta", crate::startup_fetch::OAUTH_BETA),
        (None, Some(key)) => request.header("x-api-key", key),
        (None, None) => return Err(Refusal::Other),
    };
    let response = request.send().await.map_err(|_| Refusal::Other)?;
    match response.status().as_u16() {
        200..=299 => response.json::<Value>().await.map_err(|_| Refusal::Other),
        401 => Err(Refusal::Token),
        403 => {
            // axios hands back a string only when the body is not JSON.
            let body = response.text().await.unwrap_or_default();
            let revoked = serde_json::from_str::<Value>(&body).is_err() && body.contains("OAuth token has been revoked");
            Err(if revoked { Refusal::Token } else { Refusal::Other })
        }
        _ => Err(Refusal::Other),
    }
}

pub struct Applied {
    pub on: bool,
    pub promote: Option<Option<String>>,
    persist: bool,
    price: String,
    model: String,
}

impl Applied {
    pub fn text(&self, tag: &str) -> String {
        let print = store().print;
        self.result_text(tag, print, crate::oauth::claude_ai_inference_session)
    }

    fn result_text(&self, tag: &str, print: bool, subscriber: impl FnOnce() -> bool) -> String {
        let scope = if self.persist { "" } else { " (this session only)" };
        if !self.on {
            return format!("Fast mode OFF{scope}");
        }
        let moved = if self.promote.is_some() {
            let quote = if print { "`" } else { "" };
            format!(" \u{b7} model set to {quote}{}{quote}", model_display())
        } else {
            String::new()
        };
        let credits = if !print && model_supports(&self.model) && subscriber() { " \u{b7} draws from usage credits" } else { "" };
        format!("{tag} Fast mode ON{moved} \u{b7} {}{credits}{scope}", self.price)
    }

    pub fn deprecation(&self) -> Option<String> {
        let sunset = config::growthbook_feature("tengu_sunset_penguin_opus48");
        let sunset = match &sunset {
            None => Some(OPUS48_SUNSET),
            Some(value) => value.as_str(),
        };
        if self.on { opus48_deprecation(&self.model, sunset, now_ms()) } else { None }
    }
}

const OPUS48_SUNSET: &str = "2026-11-30";

fn opus48_deprecation(model: &str, sunset: Option<&str>, now: i64) -> Option<String> {
    if crate::model::canonical(&crate::requested_model_id(model)) != "claude-opus-4-8" {
        return None;
    }
    let at = crate::tools::remote_trigger::parse_js_date(sunset?)?;
    if now >= at {
        return None;
    }
    let day = chrono::DateTime::from_timestamp_millis(at)?;
    Some(format!("Opus 4.8 fast mode is deprecated and will be removed on {}", day.format("%b %-d")))
}

pub fn toggle(enable: bool, persist: bool, model: &str) -> Result<Applied, String> {
    if enable {
        if let Some(refusal) = turn_on_refusal(persist) {
            return Err(refusal);
        }
    }
    Ok(apply(enable, persist, model))
}

pub fn turn_on_refusal(persist: bool) -> Option<String> {
    let print = store().print;
    unavailable_text(Ask { session_opt_in: false, session_only: !persist || print }).map(|reason| format!("Fast mode unavailable: {reason}"))
}

pub fn apply(enable: bool, persist: bool, model: &str) -> Applied {
    clear_cooldown();
    if enable {
        clear_rejected();
    }
    let print = store().print;
    if !persist || print {
        store().flag_override = Some(enable);
    }
    if persist {
        config::set_user_path(&["fastMode"], enable.then_some(Value::Bool(true)));
    }
    let promote = if enable { promotion(model) } else { None };
    store().session = enable;
    let priced = match &promote {
        Some(Some(opus)) => opus.clone(),
        Some(None) => crate::agent::default_model(),
        None => model.to_string(),
    };
    let price = price_text(&priced);
    Applied { on: enable, promote, persist, price, model: priced }
}

pub struct HeadlessAnswer {
    pub text: String,
    pub moved: Option<String>,
    pub deprecation: Option<String>,
}

pub async fn headless_command(args: &str, model: &str, session: &crate::startup_fetch::Session) -> HeadlessAnswer {
    let answer = |text: String| HeadlessAnswer { text, moved: None, deprecation: None };
    if !available() {
        return answer(unavailable_text(Ask::default()).unwrap_or_else(|| "Fast mode is not available".to_string()));
    }
    let arg = args.trim().to_lowercase();
    let enable = match arg.as_str() {
        "on" => true,
        "off" => false,
        "" => !active(model),
        other => return answer(format!("Unknown argument \"{other}\". Use: /fast [on|off]")),
    };
    let persist = vscode_client();
    prefetch_bounded(session).await;
    match toggle(enable, persist, model) {
        Ok(applied) => {
            let moved = applied.promote.clone().map(|target| target.unwrap_or_else(crate::agent::default_model));
            if let Some(moved) = &moved {
                store().model = moved.clone();
            }
            HeadlessAnswer { text: applied.text(GLYPH), moved, deprecation: applied.deprecation() }
        }
        Err(refusal) => answer(refusal),
    }
}

pub fn sdk_state(model: &str) -> (&'static str, Option<&'static str>) {
    let fast = session_on();
    let refused = fast && rejected(model);
    let state = if available() && allowed() && fast && !rejected(model) && model_supports(model) {
        if cooling_down() { "cooldown" } else { "on" }
    } else {
        "off"
    };
    let reason = unavailable_reason(Ask::default())
        .or(refused.then_some(Unavailable::ModelNotAllowed))
        .map(Unavailable::as_str);
    (state, reason)
}

pub fn stamp_sdk_state(map: &mut serde_json::Map<String, Value>, model: &str) {
    let (state, reason) = sdk_state(model);
    map.insert("fast_mode_state".into(), Value::String(state.into()));
    match reason {
        Some(reason) => {
            map.insert("fast_mode_disabled_reason".into(), Value::String(reason.into()));
        }
        None => {
            map.shift_remove("fast_mode_disabled_reason");
        }
    }
}

pub fn priced_display(current: &str) -> String {
    crate::model::display(&priced_model(current)).unwrap_or_else(|| "Opus".to_string())
}

pub fn research_preview(current: &str) -> bool {
    matches!(priced_model(current).as_str(), "claude-opus-4-8" | "claude-opus-5")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tag {
    Icon { cooling: bool },
    Hint { cooling: bool },
}

pub fn prompt_tag(model: &str) -> Option<Tag> {
    if !available() || !session_on() || rejected(model) {
        return None;
    }
    let cooling = cooling_down();
    if !(allowed() || cooling) {
        return None;
    }
    let mut store = store();
    let since = *store.hint_since.get_or_insert_with(std::time::Instant::now);
    Some(if since.elapsed() < HINT_FOR { Tag::Hint { cooling } } else { Tag::Icon { cooling } })
}

pub fn glyph_sgr(theme: &str) -> String {
    let open = match crate::system_theme::resolve(theme) {
        "light-ansi" => "\x1b[31m",
        "dark-ansi" => "\x1b[91m",
        "light" | "light-daltonized" => "\x1b[38;2;255;106;0m",
        _ => "\x1b[38;2;255;120;20m",
    };
    format!("{open}{GLYPH}\x1b[39m")
}

pub fn duration_text(ms: i64) -> String {
    let ms = ms.max(0);
    if ms < 60_000 {
        return format!("{}s", ms / 1000);
    }
    let (mut days, mut hours, mut minutes) = (ms / 86_400_000, ms % 86_400_000 / 3_600_000, ms % 3_600_000 / 60_000);
    let mut seconds = ((ms % 60_000) as f64 / 1000.0).round() as i64;
    if seconds == 60 {
        seconds = 0;
        minutes += 1;
    }
    if minutes == 60 {
        minutes = 0;
        hours += 1;
    }
    if hours == 24 {
        hours = 0;
        days += 1;
    }
    if days > 0 {
        return match (hours, minutes) {
            (0, 0) => format!("{days}d"),
            (_, 0) => format!("{days}d {hours}h"),
            _ => format!("{days}d {hours}h {minutes}m"),
        };
    }
    if hours > 0 {
        return match (minutes, seconds) {
            (0, 0) => format!("{hours}h"),
            (_, 0) => format!("{hours}h {minutes}m"),
            _ => format!("{hours}h {minutes}m {seconds}s"),
        };
    }
    if seconds == 0 {
        format!("{minutes}m")
    } else {
        format!("{minutes}m {seconds}s")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_saved_fast_preference_cannot_override_refusal_or_policy() {
        assert!(!effective_mode(true, true, true));
        assert!(!effective_mode(true, false, false));
        assert!(effective_mode(true, true, false));
    }

    #[test]
    fn fast_credits_only_on_subscriber_enable_in_the_terminal() {
        let mut result = Applied {
            on: true,
            persist: true,
            promote: Some(None),
            price: "$8/$40 per Mtok".into(),
            model: "claude-opus-5-5".into(),
        };
        let enabled = result.result_text(GLYPH, false, || true);
        assert!(enabled.ends_with("$8/$40 per Mtok \u{b7} draws from usage credits"));
        assert!(!enabled.contains('`'));
        assert!(!result.result_text(GLYPH, false, || false).contains("usage credits"));
        assert!(!result.result_text(GLYPH, true, || unreachable!()).contains("usage credits"));
        result.promote = None;
        result.model = "claude-haiku-4-5".into();
        assert!(!result.result_text(GLYPH, false, || unreachable!()).contains("usage credits"));
        result.model = "claude-fable-5-2".into();
        assert!(result.result_text(GLYPH, false, || true).contains("draws from usage credits"));
        result.on = false;
        assert_eq!(result.result_text(GLYPH, false, || unreachable!()), "Fast mode OFF");
    }

    #[test]
    fn an_overage_refusal_names_why_fast_mode_turned_off() {
        assert_eq!(overage_text("out_of_credits"), "Fast mode disabled \u{b7} Out of usage credits");
        assert_eq!(overage_text("org_service_level_disabled"), "Fast mode disabled \u{b7} Usage credits turned off by your organization");
        assert_eq!(overage_text("org_spend_cap_reached"), "Fast mode disabled \u{b7} usage credit limit reached");
        assert_eq!(overage_text("member_level_disabled"), "Fast mode disabled \u{b7} Usage credits turned off for your account");
        assert_eq!(overage_text("member_zero_credit_limit"), "Fast mode disabled \u{b7} Usage credits aren't available for your plan");
        assert_eq!(overage_text("unknown"), "Fast mode disabled \u{b7} Usage credits aren't available");
    }

    #[test]
    fn running_out_of_credits_reports_on_the_print_stream_once_a_turn() {
        let print = std::mem::replace(&mut store().print, true);
        rearm_turn_notices();
        overage_refused("out_of_credits");
        overage_refused("out_of_credits");
        let line = take_stream_notice("s1").expect("the stream owes the notice");
        assert_eq!(line["subtype"], "notification");
        assert_eq!(line["key"], "fast-mode-overage-rejected");
        assert_eq!(line["text"], "Fast mode disabled \u{b7} Out of usage credits");
        assert_eq!(line["color"], "error");
        assert_eq!(line["session_id"], "s1");
        assert!(take_stream_notice("s1").is_none(), "the repeat in the same turn is suppressed");
        rearm_turn_notices();
        overage_refused("org_spend_cap_reached");
        assert_eq!(take_stream_notice("s1").unwrap()["text"], "Fast mode disabled \u{b7} usage credit limit reached");
        store().print = print;
    }

    #[test]
    fn speed_refusal_names_the_model() {
        let message = "'claude-opus-5-5' does not support the `speed` parameter.";
        assert!(refuses_speed(message, "claude-opus-5-5"));
        assert!(!refuses_speed(message, "claude-sonnet-5-5"));
        assert!(!refuses_speed("speed is not supported", "claude-opus-5-5"));
    }

    #[test]
    fn the_beta_goes_ahead_of_the_trailing_ones() {
        let attempts = Attempts { fast: true, beta: true };
        let mut betas = vec!["claude-code-20250219".to_string(), "afk-mode-2026-01-31".to_string(), "cache-diagnosis-2026-04-07".to_string()];
        attempts.place_beta(&mut betas);
        assert_eq!(betas, ["claude-code-20250219", BETA, "afk-mode-2026-01-31", "cache-diagnosis-2026-04-07"]);
        let mut plain = vec!["claude-code-20250219".to_string()];
        attempts.place_beta(&mut plain);
        assert_eq!(plain, ["claude-code-20250219", BETA]);
    }

    #[test]
    fn speed_sits_before_diagnostics() {
        let mut body = serde_json::json!({"model": "m", "output_config": {}, "diagnostics": {}, "stream": true});
        place_speed(&mut body);
        let keys: Vec<&str> = body.as_object().unwrap().keys().map(String::as_str).collect();
        assert_eq!(keys, ["model", "output_config", "speed", "diagnostics", "stream"]);
    }

    #[test]
    fn whole_dollars_are_bare() {
        assert_eq!(dollars(8.0), "$8");
        assert_eq!(dollars(0.5), "$0.50");
    }

    #[test]
    fn opus48_fast_mode_is_deprecated_only_before_its_sunset() {
        let parse_js_date = crate::tools::remote_trigger::parse_js_date;
        let before = parse_js_date("2026-11-01").unwrap();
        let text = opus48_deprecation("claude-opus-4-8", Some(OPUS48_SUNSET), before);
        assert_eq!(text.as_deref(), Some("Opus 4.8 fast mode is deprecated and will be removed on Nov 30"));
        assert_eq!(
            opus48_deprecation("claude-opus-4-8", Some("2027-01-05T12:00:00Z"), before).as_deref(),
            Some("Opus 4.8 fast mode is deprecated and will be removed on Jan 5")
        );
        let sunset = parse_js_date(OPUS48_SUNSET).unwrap();
        assert_eq!(opus48_deprecation("claude-opus-4-8", Some(OPUS48_SUNSET), sunset), None);
        assert_eq!(opus48_deprecation("claude-opus-4-7", Some(OPUS48_SUNSET), before), None);
        assert_eq!(opus48_deprecation("claude-opus-4-8", Some("soon"), before), None);
        assert_eq!(opus48_deprecation("claude-opus-4-8", None, before), None);
    }

    #[test]
    fn a_switch_result_says_when_the_pick_draws_from_usage_credits() {
        use crate::fable_consent::Billing;
        assert!(draws_from_credits("claude-fable-5-2", false, true, Billing::NeedsConsent, true));
        assert!(draws_from_credits("claude-sonnet-4-6[1m]", false, true, Billing::IncludedInPlan, true));
        assert!(draws_from_credits("claude-opus-4-6[1m]", false, true, Billing::IncludedInPlan, false));
        assert!(!draws_from_credits("claude-opus-4-6[1m]", false, true, Billing::IncludedInPlan, true));
        assert!(!draws_from_credits("claude-sonnet-4-6", false, true, Billing::IncludedInPlan, true));
        assert!(!draws_from_credits("claude-fable-5-2", false, false, Billing::NeedsConsent, true));
        assert_eq!(switch_suffix(true, true, false, true), " \u{b7} Fast mode ON \u{b7} Draws from usage credits");
        assert_eq!(switch_suffix(false, true, false, false), " \u{b7} Draws from usage credits");
        assert_eq!(switch_suffix(false, false, true, true), " \u{b7} Fast mode OFF (/fast turns it on)");
        assert_eq!(switch_suffix(false, false, false, true), "");
    }
}
