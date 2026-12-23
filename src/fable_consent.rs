use std::sync::Mutex;

use serde_json::{json, Value};
use tokio::sync::{mpsc, oneshot};

use crate::config;

const FAMILIES: [&str; 5] = ["Fable", "Haiku", "Mythos", "Opus", "Sonnet"];

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Billing {
    IncludedInPlan,
    PayPerRequest,
    AdminBilled,
    NeedsConsent,
    NeedsCredits,
    OutOfCredits,
    Consented,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Choice {
    Consent,
    SwitchDefault,
    Cancelled,
}

fn family_of(model: &str) -> Option<&'static str> {
    let id = crate::model::canonical(model);
    if id == "fable" || id.starts_with("claude-fable") {
        return Some("Fable");
    }
    FAMILIES.iter().copied().find(|family| {
        let lower = family.to_ascii_lowercase();
        id == lower || id.starts_with(&format!("claude-{lower}-"))
    })
}

pub(crate) fn credits_family(model: &str) -> Option<&'static str> {
    let family = family_of(model)?;
    if family == "Fable" {
        return Some(family);
    }
    let listed = config::growthbook_feature("tengu_calm_seal")
        .and_then(|value| value.as_array().cloned())
        .is_some_and(|list| list.iter().filter_map(Value::as_str).any(|name| name.trim().eq_ignore_ascii_case(family)));
    listed.then_some(family)
}

pub(crate) fn display_name(model: &str) -> String {
    let family = family_of(model).unwrap_or("Fable");
    match crate::model::display(model) {
        Some(name) => {
            let name = name.split(" (").next().unwrap_or(&name).trim().to_string();
            if name.starts_with(family) { name } else { family.to_string() }
        }
        None => family.to_string(),
    }
}

fn account() -> Value {
    config::global_oauth_account().unwrap_or(Value::Null)
}

fn plan() -> Option<String> {
    crate::usage_credits::plan()
}

fn usage_based_seat() -> bool {
    plan().as_deref() == Some("enterprise") && account().get("seatTier").and_then(Value::as_str) == Some("enterprise_usage_based")
}

fn pay_per_request() -> bool {
    let tier = crate::oauth::load().and_then(|stored| stored.rate_limit_tier);
    !crate::tools::remote_trigger::claude_ai_subscriber() || usage_based_seat() || tier.as_deref() == Some("default_claude_zero")
}

fn admin_billed() -> bool {
    let plan = plan();
    if plan.as_deref() == Some("enterprise") && !usage_based_seat() {
        return true;
    }
    let tiers = config::growthbook_feature("tengu_saffron_credits_only_tiers")
        .and_then(|value| value.as_array().map(|list| list.iter().filter_map(Value::as_str).map(str::to_string).collect::<Vec<_>>()))
        .unwrap_or_else(|| vec!["enterprise".to_string()]);
    plan.is_some_and(|plan| tiers.contains(&plan))
}

pub(crate) fn billed_to_credits(model: &str) -> bool {
    let lattice = config::growthbook_feature("tengu_saffron_lattice").filter(Value::is_object).unwrap_or(Value::Null);
    let id = crate::model::canonical(model);
    let per_model = lattice.get("perModel").and_then(Value::as_object).and_then(|map| {
        let mut matches = map
            .iter()
            .filter(|(key, _)| crate::model::canonical(key) == id)
            .filter_map(|(_, entry)| entry.get("enabled").and_then(Value::as_bool));
        let first = matches.next()?;
        Some(if matches.any(|other| other != first) { true } else { first })
    });
    if let Some(enabled) = per_model {
        return enabled;
    }
    if lattice.get("enabled") == Some(&Value::Bool(false)) {
        return false;
    }
    lattice.get("overageConsentRequired") == Some(&Value::Bool(true)) || lattice.get("planLimitsEndDate").is_some_and(Value::is_string)
}

fn owner() -> Option<String> {
    let account = account();
    if let Some(org) = account.get("organizationUuid").and_then(Value::as_str) {
        return Some(org.to_string());
    }
    account.get("accountUuid").and_then(Value::as_str).map(|uuid| format!("acct:{uuid}"))
}

#[derive(Default)]
struct Slots {
    fallback: Vec<&'static str>,
    session: Vec<(&'static str, String)>,
}

static SLOTS: Mutex<Option<Slots>> = Mutex::new(None);

fn slots<T>(f: impl FnOnce(&mut Slots) -> T) -> T {
    f(SLOTS.lock().unwrap_or_else(|error| error.into_inner()).get_or_insert_with(Slots::default))
}

fn record_of(root: &Value, family: &str) -> Value {
    if family == "Fable" {
        root.get("fableOverageConsentV2").cloned().unwrap_or(Value::Null)
    } else {
        root.pointer(&format!("/usageCreditsOnlyModelConsent/{family}")).cloned().unwrap_or(Value::Null)
    }
}

pub(crate) fn consented(family: &'static str) -> bool {
    let Some(owner) = owner() else { return slots(|slots| slots.fallback.contains(&family)) };
    let account = account();
    let personal = account.get("accountUuid").and_then(Value::as_str).map(|uuid| format!("acct:{uuid}"));
    let session = slots(|slots| slots.session.iter().find(|(name, _)| *name == family).map(|(_, key)| key.clone()));
    if session.is_some_and(|key| key == owner || Some(&key) == personal.as_ref()) {
        return true;
    }
    let record = record_of(&config::read_global_root(), family);
    let org = account.get("organizationUuid").and_then(Value::as_str);
    org.is_some_and(|org| record.get(org) == Some(&Value::Bool(true)))
        || personal.is_some_and(|key| record.get(&key) == Some(&Value::Bool(true)))
}

pub(crate) fn apply_record(root: &mut Value, family: &str, owner: &str) {
    let Some(object) = root.as_object_mut() else { return };
    let slot = if family == "Fable" {
        object.entry("fableOverageConsentV2").or_insert_with(|| json!({}))
    } else {
        let all = object.entry("usageCreditsOnlyModelConsent").or_insert_with(|| json!({}));
        if !all.is_object() {
            *all = json!({});
        }
        all.as_object_mut().map(|all| all.entry(family).or_insert_with(|| json!({}))).expect("object")
    };
    if !slot.is_object() {
        *slot = json!({});
    }
    if let Some(slot) = slot.as_object_mut() {
        slot.insert(owner.to_string(), Value::Bool(true));
    }
}

pub(crate) fn record(family: &'static str) {
    let Some(owner) = owner() else {
        slots(|slots| slots.fallback.push(family));
        return;
    };
    if record_of(&config::read_global_root(), family).get(&owner) == Some(&Value::Bool(true)) {
        return;
    }
    let _ = config::transact_global(|root| {
        apply_record(root, family, &owner);
        Ok(())
    });
}

fn record_session(family: &'static str) {
    match owner() {
        None => slots(|slots| slots.fallback.push(family)),
        Some(owner) => slots(|slots| {
            slots.session.retain(|(name, _)| *name != family);
            slots.session.push((family, owner));
        }),
    }
}

pub(crate) fn overage_usable() -> bool {
    match config::read_global_root().get("cachedExtraUsageDisabledReason") {
        None => false,
        Some(Value::Null) => true,
        Some(reason) => matches!(reason.as_str(), Some("org_level_disabled_until" | "org_spend_cap_reached" | "out_of_credits")),
    }
}

pub(crate) fn remember_overage(reason: Option<&str>) {
    let next = reason.map_or(Value::Null, |reason| json!(reason));
    if config::read_global_root().get("cachedExtraUsageDisabledReason") == Some(&next) {
        return;
    }
    let _ = config::transact_global(|root| {
        if let Some(object) = root.as_object_mut() {
            object.insert("cachedExtraUsageDisabledReason".into(), next);
        }
        Ok(())
    });
}

pub(crate) fn observe_response(headers: &reqwest::header::HeaderMap) {
    let reason = headers.get("anthropic-ratelimit-unified-overage-disabled-reason").and_then(|value| value.to_str().ok());
    remember_overage(reason);
}

pub(crate) fn billing(model: &str) -> Billing {
    let Some(family) = credits_family(model) else { return Billing::IncludedInPlan };
    if pay_per_request() {
        return Billing::PayPerRequest;
    }
    if admin_billed() {
        return Billing::AdminBilled;
    }
    if !billed_to_credits(model) && !credits_required() {
        return Billing::IncludedInPlan;
    }
    if !consented(family) {
        return Billing::NeedsConsent;
    }
    if !overage_usable() {
        return Billing::NeedsCredits;
    }
    if config::read_global_root().get("cachedExtraUsageDisabledReason").and_then(Value::as_str) == Some("out_of_credits") {
        return Billing::OutOfCredits;
    }
    Billing::Consented
}

pub(crate) fn needs_prompt(model: &str) -> bool {
    matches!(billing(model), Billing::NeedsConsent | Billing::NeedsCredits)
}

pub(crate) fn switch_needs_prompt(model: &str) -> bool {
    matches!(billing(model), Billing::NeedsConsent | Billing::NeedsCredits | Billing::OutOfCredits)
}

pub(crate) fn request_blocked(model: &str) -> bool {
    config::growthbook_feature("tengu-model-error-overrides")
        .and_then(|overrides| overrides.get(crate::model::canonical(model)).cloned())
        .and_then(|entry| entry.get("block").and_then(Value::as_str).map(str::to_string))
        .is_some_and(|block| !block.trim().is_empty())
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Live {
    Enabled,
    Blocked,
    Disabled,
    Unknown,
}

pub(crate) async fn live_check() -> Live {
    let Some(token) = crate::cloud::claude_ai_token() else { return Live::Unknown };
    let Ok(usage) = crate::usage_credits::usage_read(&token, "", false).await else { return Live::Unknown };
    let extra = usage.get("extra_usage").cloned().unwrap_or(Value::Null);
    if extra.get("is_enabled") == Some(&Value::Bool(true)) {
        remember_overage(None);
        return Live::Enabled;
    }
    let reason = extra.get("disabled_reason").and_then(Value::as_str);
    if matches!(reason, Some("org_level_disabled_until" | "org_spend_cap_reached" | "out_of_credits")) {
        remember_overage(reason);
        return Live::Blocked;
    }
    if extra.get("is_enabled") == Some(&Value::Bool(false)) { Live::Disabled } else { Live::Unknown }
}

pub(crate) async fn set_up_credits(skip_live_check: bool) -> bool {
    if !skip_live_check && matches!(live_check().await, Live::Enabled | Live::Blocked) {
        return true;
    }
    let ok = crate::usage_credits::setup_overage_billing().await;
    if ok {
        remember_overage(None);
    }
    ok
}

pub(crate) async fn give_consent(model: &str, session_only: bool) -> bool {
    let family = credits_family(&crate::model::canonical(model)).unwrap_or("Fable");
    if session_only {
        record_session(family);
    } else {
        record(family);
    }
    if !overage_usable() {
        live_check().await;
    }
    !needs_prompt(model)
}

pub(crate) fn fallback_model() -> Option<String> {
    fallback_model_for(crate::env_registry::env_bool("CLAUDE_CODE_NO_MODEL_FALLBACK"))
}

pub(crate) fn fallback_model_for(no_fallback: bool) -> Option<String> {
    if no_fallback {
        return None;
    }
    let default = crate::agent::default_model();
    if credits_family(&default).is_none() {
        return Some(default);
    }
    ["opus", "sonnet", "haiku"]
        .into_iter()
        .map(crate::model::family_default)
        .find(|model| credits_family(model).is_none() && crate::model::access::permitted(model))
}

/// The model that goes on when the user declines: `resting` for a model that
/// runs only in plan mode, else the fallback of the session.
fn fallback_of(resting: Option<&str>) -> Option<String> {
    match resting {
        Some(model) => (!crate::env_registry::env_bool("CLAUDE_CODE_NO_MODEL_FALLBACK")).then(|| model.to_string()),
        None => fallback_model(),
    }
}

pub(crate) struct Ask {
    pub model: String,
    pub fallback: Option<String>,
    pub reply: oneshot::Sender<Choice>,
}

static SERVER: Mutex<Option<mpsc::UnboundedSender<Ask>>> = Mutex::new(None);

pub(crate) fn serve() -> mpsc::UnboundedReceiver<Ask> {
    let (sender, receiver) = mpsc::unbounded_channel();
    *SERVER.lock().unwrap_or_else(|error| error.into_inner()) = Some(sender);
    receiver
}

pub(crate) fn served() -> bool {
    SERVER.lock().unwrap_or_else(|error| error.into_inner()).as_ref().is_some_and(|sender| !sender.is_closed())
        || crate::sdk_control::host::supports_dialog(DIALOG_KIND)
}

const DIALOG_KIND: &str = "fable_overage_consent_prompt";

struct Asked {
    choice: Option<Choice>,
    over_bridge: bool,
}

fn remote_choice(reply: crate::bridge::dialog::Reply) -> Choice {
    match reply {
        crate::bridge::dialog::Reply::Completed(result) => match result.as_str() {
            Some("consent") => Choice::Consent,
            Some("switch_default") => Choice::SwitchDefault,
            _ => Choice::Cancelled,
        },
        crate::bridge::dialog::Reply::Cancelled => Choice::Cancelled,
    }
}

async fn ask(model: &str, fallback: Option<String>, abort: &std::sync::atomic::AtomicBool) -> Option<Asked> {
    enum Next {
        Local(Option<Choice>),
        Remote(Option<crate::bridge::dialog::Reply>),
        Tick,
    }
    let (reply, mut answer) = oneshot::channel();
    let Some(sender) = SERVER.lock().unwrap_or_else(|error| error.into_inner()).clone().filter(|sender| !sender.is_closed()) else {
        // No terminal: the stream-json host that declared the kind answers.
        use crate::sdk_control::host::{request_user_dialog, Dialog};
        let payload = json!({ "overagesEnabled": overage_usable(), "modelName": display_name(model), "model": model });
        return match request_user_dialog(DIALOG_KIND, payload, None, None, abort).await? {
            Dialog::Completed(result) => Some(Asked { choice: Some(remote_choice(crate::bridge::dialog::Reply::Completed(result))), over_bridge: false }),
            Dialog::Cancelled { deadline: true } => Some(Asked { choice: None, over_bridge: false }),
            Dialog::Cancelled { deadline: false } => Some(Asked { choice: Some(Choice::Cancelled), over_bridge: false }),
        };
    };
    sender.send(Ask { model: model.to_string(), fallback, reply }).ok()?;
    let payload = json!({ "overagesEnabled": overage_usable(), "modelName": display_name(model), "model": model });
    let mut forwarded = crate::bridge::dialog::forward(DIALOG_KIND, payload);
    let withdraw = |forwarded: &Option<crate::bridge::dialog::Forwarded>| {
        if let Some(forwarded) = forwarded {
            crate::bridge::dialog::withdraw(&forwarded.request_id);
        }
    };
    loop {
        let next = {
            let remote = async {
                match forwarded.as_mut() {
                    Some(forwarded) => (&mut forwarded.reply).await.ok(),
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                answered = &mut answer => Next::Local(answered.ok()),
                replied = remote => Next::Remote(replied),
                _ = tokio::time::sleep(std::time::Duration::from_millis(100)) => Next::Tick,
            }
        };
        match next {
            Next::Local(choice) => {
                withdraw(&forwarded);
                return Some(Asked { choice, over_bridge: false });
            }
            Next::Remote(Some(reply)) => return Some(Asked { choice: Some(remote_choice(reply)), over_bridge: true }),
            // The Remote Control session went away: the terminal still asks.
            Next::Remote(None) => forwarded = None,
            // The turn's abort signal closes the prompt (`ee.abort()` on `Z`).
            Next::Tick if abort.load(std::sync::atomic::Ordering::SeqCst) => {
                withdraw(&forwarded);
                return Some(Asked { choice: None, over_bridge: false });
            }
            Next::Tick => {}
        }
    }
}

fn unanswered_text(model: &str, over_bridge: bool) -> String {
    let tail = if over_bridge {
        "was closed from Remote Control without a choice \u{2014} nothing was sent \u{b7} it asks again on your next message, or /model to change"
    } else {
        "went unanswered \u{2014} nothing was sent \u{b7} answer it where this session is running, or /model to change"
    };
    let name = display_name(model);
    if billed_to_credits(model) || family_of(model) != Some("Fable") {
        format!("{name} now uses usage credits \u{b7} the prompt to confirm {tail}")
    } else {
        format!("Fable limit reached \u{b7} continuing on {name} uses usage credits, and the prompt to confirm {tail}")
    }
}

pub(crate) enum Gate {
    Proceed,
    Switch { model: String, notice: Option<String> },
    Stop(String),
}

static SWITCHED: Mutex<Option<String>> = Mutex::new(None);

pub(crate) fn take_switch() -> Option<String> {
    SWITCHED.lock().unwrap_or_else(|error| error.into_inner()).take()
}

pub(crate) fn adopt_session_model(model: &str) {
    *SWITCHED.lock().unwrap_or_else(|error| error.into_inner()) = Some(model.to_string());
}

fn persist_default(original: &str, fallback: &str) -> bool {
    if crate::runtime_env::var("ANTHROPIC_MODEL").is_ok_and(|value| !value.is_empty()) {
        return false;
    }
    let Some(family) = credits_family(original) else { return false };
    let settings = config::config_dir().join("settings.json");
    let saved = std::fs::read(&settings)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        .and_then(|root| root.get("model").and_then(Value::as_str).map(str::to_string));
    if !saved.is_some_and(|model| credits_family(&crate::agent::resolve_model_alias(&model)) == Some(family)) {
        return false;
    }
    config::set_user_path(&["model"], Some(json!(fallback)));
    true
}

fn no_fallback_text(model: &str) -> String {
    if crate::env_registry::env_bool("CLAUDE_CODE_NO_MODEL_FALLBACK") {
        "CLAUDE_CODE_NO_MODEL_FALLBACK is set: model substitution is disabled \u{b7} unset it to allow the swap".to_string()
    } else {
        format!("Your model policy only allows {}, which requires usage credits \u{b7} /model to set it up", display_name(model))
    }
}

/// Moves the session, or only its plan mode, from `model` to `fallback`.
fn decline(model: &str, fallback: &str, plan_only: bool, save: bool) -> String {
    let shown = |id: &str| crate::model::display(id).unwrap_or_else(|| id.to_string());
    let moved = if plan_only {
        crate::plan_model::decline();
        format!("Plan mode uses {} for this session", shown(fallback))
    } else {
        let persisted = save && persist_default(model, fallback);
        adopt_session_model(fallback);
        format!("Switched to {} {}", shown(fallback), if persisted { "\u{2014} now your default model" } else { "for this session" })
    };
    format!("{moved} \u{b7} {} requires usage credits \u{b7} /model to change", shown(model))
}

/// Asks before a model that costs usage credits runs. `resting` is the
/// execution model when `model` runs only because the session is in plan mode.
pub(crate) async fn gate(model: &str, resting: Option<&str>, main_thread: bool, abort: &std::sync::atomic::AtomicBool) -> Gate {
    if !served() || !needs_prompt(model) || request_blocked(model) {
        return Gate::Proceed;
    }
    let fallback = fallback_of(resting);
    if !main_thread {
        return match fallback {
            Some(model) => Gate::Switch { model, notice: None },
            None => Gate::Stop(no_fallback_text(model)),
        };
    }
    let (choice, over_bridge) = match ask(model, fallback.clone(), abort).await {
        Some(Asked { choice: None, .. }) => return Gate::Stop(unanswered_text(model, false)),
        Some(Asked { choice: Some(Choice::Cancelled), over_bridge: true }) => return Gate::Stop(unanswered_text(model, true)),
        Some(Asked { choice: Some(choice), over_bridge }) => (choice, over_bridge),
        None => (Choice::Cancelled, false),
    };
    // A consent over Remote Control holds for this session only.
    if choice == Choice::Consent && give_consent(model, over_bridge).await {
        return Gate::Proceed;
    }
    let Some(fallback) = fallback else { return Gate::Stop(no_fallback_text(model)) };
    let save = choice == Choice::SwitchDefault && !over_bridge;
    let notice = decline(model, &fallback, resting.is_some(), save);
    Gate::Switch { model: fallback, notice: Some(notice) }
}

static CREDITS_REQUIRED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn credits_required() -> bool {
    CREDITS_REQUIRED.load(std::sync::atomic::Ordering::SeqCst)
}

pub(crate) fn observe_overage_in_use(model: &str, limits: &crate::quota_state::Limits) {
    if !limits.overage_in_use {
        return;
    }
    let covered = limits.is_using_overage && limits.rate_limit_type.as_deref() != Some("seven_day_overage_included");
    let usage_based = account().get("billingType").and_then(Value::as_str) == Some("usage_based");
    let Some(family) = credits_family(model) else { return };
    if !covered && !usage_based && !pay_per_request() && !admin_billed() && !consented(family) {
        CREDITS_REQUIRED.store(true, std::sync::atomic::Ordering::SeqCst);
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct OverageEvent {
    pub model: String,
    pub covered: bool,
    pub long_context: bool,
}

static OVERAGE_LISTENING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static OVERAGE_EVENTS: std::sync::Mutex<Vec<OverageEvent>> = std::sync::Mutex::new(Vec::new());

pub(crate) fn listen_overage_in_use() {
    OVERAGE_LISTENING.store(true, std::sync::atomic::Ordering::SeqCst);
}

pub(crate) fn take_overage_events() -> Vec<OverageEvent> {
    std::mem::take(&mut *OVERAGE_EVENTS.lock().unwrap_or_else(|error| error.into_inner()))
}

fn emit_overage(event: OverageEvent) {
    if OVERAGE_LISTENING.load(std::sync::atomic::Ordering::SeqCst) {
        OVERAGE_EVENTS.lock().unwrap_or_else(|error| error.into_inner()).push(event);
    }
}

const LONG_CONTEXT_TOKENS: u64 = 200_000;

pub(crate) struct OverageWatch {
    armed: Option<(String, bool)>,
    prompt_tokens: u64,
}

impl OverageWatch {
    pub(crate) fn new(model: &str, limits: &crate::quota_state::Limits) -> OverageWatch {
        let window = limits.is_using_overage
            || limits.rate_limit_type.as_deref().is_some_and(|kind| kind.starts_with("five_hour") || kind.starts_with("seven_day"));
        let covered = limits.is_using_overage || window && config::growthbook_feature("tengu_hazy_horizon") == Some(Value::Bool(true));
        OverageWatch { armed: limits.overage_in_use.then(|| (model.to_string(), covered)), prompt_tokens: 0 }
    }

    pub(crate) fn observe(&mut self, event: &crate::api::StreamEvent) {
        let usage = match event {
            crate::api::StreamEvent::MessageStart { usage, .. } | crate::api::StreamEvent::MessageDelta { usage, .. } => usage,
            crate::api::StreamEvent::MessageStop => {
                if let Some((model, covered)) = self.armed.take() {
                    let long_context = long_context_model(&model) && self.prompt_tokens > LONG_CONTEXT_TOKENS;
                    emit_overage(OverageEvent { model, covered, long_context });
                }
                return;
            }
            _ => return,
        };
        let tokens = usage.input_tokens + usage.cache_read_input_tokens + usage.cache_creation_input_tokens;
        self.prompt_tokens = self.prompt_tokens.max(tokens);
    }
}

fn long_context_model(model: &str) -> bool {
    let suffixed = model.to_ascii_lowercase().contains("[1m]") && config::env_flag("CLAUDE_CODE_DISABLE_1M_CONTEXT") != Some(true);
    suffixed || crate::model::access::native_1m(model)
}

pub(crate) fn credits_notice(event: &OverageEvent) -> Option<(String, bool)> {
    let family = credits_family(&event.model)?;
    if event.covered || event.long_context {
        return None;
    }
    if account().get("billingType").and_then(Value::as_str) == Some("usage_based") || pay_per_request() {
        return None;
    }
    Some((display_name(&event.model), consented(family)))
}

pub(crate) fn long_context_credits(message: &str) -> bool {
    message.contains("Extra usage is required for long context") || message.contains("Usage credits are required for long context")
}

pub(crate) fn note_refusal(model: &str, refused: &crate::quota_state::Limits, header_reason: Option<&str>, message: &str) {
    let credits = refused.rate_limit_type.as_deref() == Some("seven_day_overage_included")
        || refused.error_code.as_deref() == Some("credits_required");
    if credits_family(model).is_none() || long_context_credits(message) || !credits {
        return;
    }
    let reason = header_reason.or(refused.overage_disabled_reason.as_deref());
    if refused.rate_limit_type.is_none() && !matches!(reason, Some("fetch_error" | "unknown")) {
        CREDITS_REQUIRED.store(true, std::sync::atomic::Ordering::SeqCst);
    }
}

pub(crate) fn compaction_needs_fallback(model: &str) -> bool {
    served() && needs_prompt(model) && !request_blocked(model)
}

pub(crate) fn compaction_unavailable(model: &str) -> String {
    if crate::env_registry::env_bool("CLAUDE_CODE_NO_MODEL_FALLBACK") {
        "Compaction unavailable: CLAUDE_CODE_NO_MODEL_FALLBACK is set and model substitution is disabled \u{b7} unset it to allow the swap".to_string()
    } else {
        format!("Compaction unavailable: your model policy only allows {}, which requires usage credits \u{b7} /model to set it up", display_name(model))
    }
}

pub(crate) fn dimmed_picker_row(model: &str) -> Option<&'static str> {
    let dim = config::growthbook_feature("tengu_saffron_picker_dim") == Some(Value::Bool(true));
    let manages = crate::usage_credits::manages_own_credits(crate::usage_credits::plan().as_deref());
    let off = matches!(
        config::read_global_root().get("cachedExtraUsageDisabledReason").and_then(Value::as_str),
        Some("org_level_disabled" | "overage_not_provisioned")
    );
    if !dim || manages || !off || credits_family(model).is_none() {
        return None;
    }
    if matches!(billing(model), Billing::PayPerRequest | Billing::IncludedInPlan) {
        return None;
    }
    Some(if billed_to_credits(model) { "" } else { " \u{2014} requires usage credits" })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn start(tokens: u64) -> crate::api::StreamEvent {
        let usage = crate::api::Usage { input_tokens: 10, cache_read_input_tokens: tokens - 10, ..Default::default() };
        crate::api::StreamEvent::MessageStart { id: "msg".into(), usage, model: String::new(), raw_usage: Value::Null, raw_message: Value::Null, whole: false }
    }

    fn ours(model: &str) -> Vec<OverageEvent> {
        take_overage_events().into_iter().filter(|event| event.model == model).collect()
    }

    #[test]
    fn an_overage_answer_is_emitted_when_it_ends_with_its_long_context_flag() {
        listen_overage_in_use();
        let limits = crate::quota_state::Limits { overage_in_use: true, ..Default::default() };
        let long = "claude-fable-watch-test[1m]";
        let mut watch = OverageWatch::new(long, &limits);
        watch.observe(&start(250_000));
        assert!(ours(long).is_empty(), "nothing before message_stop");
        watch.observe(&crate::api::StreamEvent::MessageStop);
        let expected_long = config::env_flag("CLAUDE_CODE_DISABLE_1M_CONTEXT") != Some(true);
        assert_eq!(ours(long), vec![OverageEvent { model: long.into(), covered: false, long_context: expected_long }]);
        let short = "claude-fable-watch-test";
        let mut watch = OverageWatch::new(short, &limits);
        watch.observe(&start(250_000));
        watch.observe(&crate::api::StreamEvent::MessageStop);
        assert_eq!(ours(short), vec![OverageEvent { model: short.into(), covered: false, long_context: false }]);
        let covered = crate::quota_state::Limits { overage_in_use: true, is_using_overage: true, ..Default::default() };
        let paid = "claude-fable-watch-test-covered";
        let mut watch = OverageWatch::new(paid, &covered);
        watch.observe(&crate::api::StreamEvent::MessageStop);
        assert!(ours(paid)[0].covered);
        let quiet = "claude-fable-watch-test-quiet";
        let mut watch = OverageWatch::new(quiet, &crate::quota_state::Limits::default());
        watch.observe(&crate::api::StreamEvent::MessageStop);
        assert!(ours(quiet).is_empty());
    }

    #[test]
    fn a_covered_or_long_context_answer_brings_no_credits_notice() {
        for (covered, long_context) in [(true, false), (false, true)] {
            let event = OverageEvent { model: "claude-fable-5".into(), covered, long_context };
            assert!(credits_notice(&event).is_none());
        }
        let haiku = OverageEvent { model: "claude-haiku-4-5".into(), covered: false, long_context: false };
        assert!(credits_notice(&haiku).is_none());
    }

    #[test]
    fn fable_consent_is_recorded_under_the_organization() {
        let mut root = json!({});
        apply_record(&mut root, "Fable", "org-1111");
        assert_eq!(root["fableOverageConsentV2"], json!({"org-1111": true}));
        assert!(root.get("usageCreditsOnlyModelConsent").is_none());
        assert_eq!(record_of(&root, "Fable").get("org-1111"), Some(&Value::Bool(true)));
    }

    #[test]
    fn other_families_nest_under_usage_credits_only_model_consent() {
        let mut root = json!({});
        apply_record(&mut root, "Opus", "acct:acc-0000");
        assert_eq!(root["usageCreditsOnlyModelConsent"], json!({"Opus": {"acct:acc-0000": true}}));
        assert!(root.get("fableOverageConsentV2").is_none());
        apply_record(&mut root, "Fable", "org-1111");
        assert_eq!(root["fableOverageConsentV2"], json!({"org-1111": true}));
        assert_eq!(root["usageCreditsOnlyModelConsent"]["Opus"], json!({"acct:acc-0000": true}));
    }

    #[test]
    fn a_record_replaces_a_non_object_slot() {
        let mut root = json!({"fableOverageConsentV2": true});
        apply_record(&mut root, "Fable", "org-1111");
        assert_eq!(root["fableOverageConsentV2"], json!({"org-1111": true}));
    }
}
