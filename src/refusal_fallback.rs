use serde_json::Value;

use crate::config;
use crate::model;

const OPUS_4_8: &str = "claude-opus-4-8";

const WIDE_WINDOW: u64 = 1_000_000;

#[derive(Clone, Debug)]
pub(crate) struct Stamp {
    pub from_model: String,
    pub category: Option<String>,
    pub original_request_id: Option<String>,
    pub credit_token: Option<String>,
}

impl Stamp {
    pub(crate) fn headers(&self) -> Vec<(&'static str, &str)> {
        if !crate::tips::first_party_backend() {
            return Vec::new();
        }
        [
            ("x-cc-fallback-from-model", Some(self.from_model.as_str())),
            ("x-cc-fallback-category", self.category.as_deref()),
            ("x-cc-fallback-trigger", Some("refusal")),
            ("x-cc-original-request-id", self.original_request_id.as_deref()),
        ]
        .into_iter()
        .filter_map(|(name, value)| value.filter(|value| printable(value)).map(|value| (name, value)))
        .collect()
    }
}

fn printable(value: &str) -> bool {
    let bytes = value.as_bytes();
    bytes.len() <= 255
        && bytes.first().is_some_and(|first| (0x21..=0x7e).contains(first))
        && bytes[1..].iter().all(|byte| (0x20..=0x7e).contains(byte))
}

pub(crate) struct Refusal<'a> {
    pub details: Option<&'a Value>,
    pub request_id: Option<String>,
}

impl Refusal<'_> {
    pub(crate) fn category(&self) -> Option<String> {
        self.details.and_then(|details| details.get("category")).and_then(Value::as_str).map(str::to_string)
    }

    pub(crate) fn explanation(&self) -> Option<String> {
        self.details.and_then(|details| details.get("explanation")).and_then(Value::as_str).map(str::to_string)
    }

    fn credit_token(&self) -> Option<String> {
        self.details
            .and_then(|details| details.get("fallback_credit_token"))
            .and_then(Value::as_str)
            .filter(|token| (1..=2048).contains(&token.encode_utf16().count()))
            .map(str::to_string)
    }

    pub(crate) fn stamp(&self, refusing: &str) -> Stamp {
        Stamp {
            from_model: refusing.to_string(),
            category: self.category(),
            original_request_id: self.request_id.clone(),
            credit_token: self.credit_token().filter(|_| credit_applies()),
        }
    }
}

fn credit_applies() -> bool {
    match crate::tips::provider() {
        "firstParty" => crate::tips::first_party_backend() && crate::wif::dispatch_first_party(),
        "foundry" => true,
        _ => false,
    }
}

fn strip_1m(model: &str) -> String {
    let lower = model.to_ascii_lowercase();
    let mut out = String::with_capacity(model.len());
    let mut rest = 0;
    while let Some(at) = lower[rest..].find("[1m]") {
        out.push_str(&model[rest..rest + at]);
        rest += at + 4;
    }
    out.push_str(&model[rest..]);
    out
}

fn tagged_1m(model: &str) -> bool {
    model.to_ascii_lowercase().contains("[1m]")
}

fn wide(model: &str) -> bool {
    tagged_1m(model) && config::env_flag("CLAUDE_CODE_DISABLE_1M_CONTEXT") != Some(true)
}

fn window(model: &str) -> u64 {
    config::context_window(model)
}

fn identity(model: &str) -> String {
    model::canonical(&strip_1m(model))
}

fn rules_model(model: &str) -> String {
    model::rules_id(&strip_1m(model))
}

pub(crate) fn smaller_window(original: &str, candidate: &str) -> bool {
    window(candidate) < window(original)
}

fn short_only(model: &str) -> bool {
    let id = identity(model);
    id.contains("claude-3-") || matches!(id.as_str(), "claude-opus-4-0" | "claude-opus-4-1" | "claude-opus-4-5" | "claude-haiku-4-5")
}

fn may_widen(model: &str) -> bool {
    if short_only(model) {
        return false;
    }
    let id = identity(model);
    if !id.starts_with("claude-") || !id.contains("opus") || !first_party_family() {
        return true;
    }
    crate::tips::provider() == "firstParty" && config::env_flag("CLAUDE_CODE_DISABLE_1M_CONTEXT") != Some(true)
}

fn first_party_family() -> bool {
    matches!(crate::tips::provider(), "firstParty" | "anthropicAws" | "anthropicGoogleCloud" | "gateway")
}

fn is_opus(model: &str) -> bool {
    identity(model).contains("opus")
}

fn allowed(model: &str) -> bool {
    !model::access::entitlement_refused(model) && model::access::permitted(model)
}

fn inference_only_login() -> bool {
    if crate::tips::provider() != "firstParty" || crate::runtime_env::var("ANTHROPIC_API_KEY").is_ok_and(|key| !key.is_empty()) {
        return false;
    }
    let rows = config::read_global_root().get("modelAccessCache").and_then(Value::as_array).map_or(0, Vec::len);
    // A long-lived `CLAUDE_CODE_OAUTH_TOKEN` carries the inference scope alone.
    if crate::runtime_env::var("CLAUDE_CODE_OAUTH_TOKEN").is_ok_and(|token| !token.trim().is_empty()) {
        return rows == 0;
    }
    let Some(stored) = crate::oauth::load() else { return false };
    !stored.scopes.iter().any(|scope| scope == "user:profile") && rows == 0
}

fn opus_5_held_back(model: &str) -> bool {
    identity(model) == "claude-opus-5" && inference_only_login()
}

fn held_back(model: String) -> String {
    if opus_5_held_back(&model) { OPUS_4_8.to_string() } else { model }
}

fn provider_id(id: &str) -> Option<String> {
    let family = ["opus", "sonnet", "haiku"].into_iter().find(|family| id.contains(family));
    if let Some(configured) = family.and_then(model::env_model) {
        let canonical = model::canonical(&configured);
        let family = family?;
        return (!canonical.starts_with("claude-") || canonical.contains(family)).then_some(configured);
    }
    let default = model::family_default("opus");
    model::picker_rows("", &default, None)
        .into_iter()
        .filter(|row| !row.disabled && !row.value.is_empty())
        .map(|row| row.value.strip_suffix("[1m]").map_or_else(|| row.value.clone(), str::to_string))
        .find(|value| model::picker_model(value) == id)
}

fn opus_lineup() -> Vec<&'static str> {
    model::MODEL_CATALOG.iter().rev().map(|row| row.id).filter(|id| id.contains("opus")).collect()
}

fn walk(model: Option<String>, walk_down: bool) -> Option<String> {
    let model = model?;
    if allowed(&model) {
        return Some(model);
    }
    if !walk_down {
        return None;
    }
    opus_lineup().into_iter().find(|id| !opus_5_held_back(id) && allowed(id)).map(str::to_string)
}

fn fitting(model: &str, candidate: String, caller_checks_fit: bool) -> Option<String> {
    let needed = window(model);
    if window(&candidate) >= needed {
        if wide(&candidate) {
            if !wide(model) {
                let narrowed = strip_1m(&candidate);
                return (window(&narrowed) >= needed).then_some(narrowed);
            }
            if short_only(&candidate) {
                return None;
            }
        }
        return Some(candidate);
    }
    let narrowed = strip_1m(&candidate);
    let widened = format!("{}[1m]", candidate.trim_end_matches("[1m]"));
    let widened_window = window(&widened);
    if caller_checks_fit && needed > WIDE_WINDOW && widened_window <= window(&narrowed) {
        return Some(narrowed);
    }
    if !wide(model) {
        return None;
    }
    (may_widen(&widened) && widened_window >= needed).then_some(widened)
}

fn roster_listed(model: &str) -> bool {
    let Some(Value::Array(ids)) = config::growthbook_feature("tengu_loggia_roster") else { return false };
    let wanted = model::canonical(model);
    ids.iter().filter_map(Value::as_str).any(|id| model::canonical(id.trim()) == wanted)
}

fn target(model: &str) -> Option<String> {
    let id = identity(model);
    let listed = roster_listed(model);
    if id.starts_with("claude-mythos-") && !listed {
        return None;
    }
    if model::env_capability(&id, "refusal_fallback") == Some(false) || model::has_capability(&id, "no_refusal_fallback") == Some(true) {
        return None;
    }
    let flagged = model::has_capability(&id, "refusal_fallback") == Some(true);
    let mitigated = model::env_capability(&id, "fable_5_mitigations")
        .or_else(|| (model::has_capability(&id, "fable_5_mitigations") == Some(true)).then_some(true))
        .unwrap_or(id == "claude-mythos-5");
    let known = model::info(&id).is_some();
    if !flagged && known && !id.starts_with("claude-fable-") && !mitigated && !fable_env(model) && !listed {
        return None;
    }
    if !first_party_family() {
        return provider_id(OPUS_4_8);
    }
    let opus = held_back(model::family_default("opus"));
    if !is_opus(&opus) {
        return None;
    }
    Some(if tagged_1m(model) { opus } else { strip_1m(&opus) })
}

fn armed_for(model: &str, caller_checks_fit: bool) -> Option<String> {
    let aimed = target(model);
    if let Some(fit) = walk(aimed.clone(), true).and_then(|candidate| fitting(model, candidate, caller_checks_fit)) {
        return Some(fit);
    }
    let self_target = aimed.is_some()
        && routes(model).iter().any(|(_, mapped)| mapped.as_deref().is_some_and(|mapped| resolve(mapped, None, model, caller_checks_fit).is_some()));
    self_target.then(|| model.to_string())
}

pub(crate) fn enabled() -> bool {
    !crate::env_registry::env_bool("CLAUDE_CODE_DISABLE_REFUSAL_FALLBACK")
        && !crate::env_registry::env_bool("CLAUDE_CODE_NO_MODEL_FALLBACK")
}

fn switch_models_on_flag() -> bool {
    config::setting_by_source("switchModelsOnFlag").last().is_none_or(|(_, value)| value != &Value::Bool(false))
}

const DIALOG_KIND: &str = "refusal_fallback_prompt";

fn host_shows_prompt() -> bool {
    crate::sdk_control::host::supports_dialog(DIALOG_KIND)
}

pub(crate) fn asks_host(main_thread: bool) -> bool {
    main_thread && !switch_models_on_flag() && host_shows_prompt()
}

pub(crate) fn armed(model: &str, main_thread: bool) -> Option<String> {
    if !enabled() || main_thread && !switch_models_on_flag() {
        return None;
    }
    armed_for(model, false)
}

fn suppressed(main_thread: bool, agent_thread: bool) -> bool {
    (agent_thread || main_thread && !host_shows_prompt()) && !switch_models_on_flag()
}

fn armed_with_fit(model: &str, main_thread: bool, agent_thread: bool, caller_checks_fit: bool) -> Option<String> {
    if !enabled() || suppressed(main_thread, agent_thread) {
        return None;
    }
    armed_for(model, caller_checks_fit)
}

fn cyber_verified(details: Option<&Value>) -> bool {
    let Some(details) = details.filter(|_| first_party_family()) else { return false };
    if details.get("category").and_then(Value::as_str) != Some("cyber") {
        return false;
    }
    let Some(verification) = details.get("cyber_verification") else { return false };
    match verification.get("type").and_then(Value::as_str) {
        Some("active") => matches!(verification.get("tier").and_then(Value::as_str), Some("a" | "b" | "c")),
        Some("inactive") => matches!(
            verification.get("reason").and_then(Value::as_str),
            Some("not_assigned_but_organization_approved" | "organization_not_approved")
        ),
        _ => false,
    }
}

fn with_verification(text: String, details: Option<&Value>) -> String {
    if !cyber_verified(details) {
        return text;
    }
    let Some(verification) = details.and_then(|details| details.get("cyber_verification")) else { return text };
    let key = if verification.get("type").and_then(Value::as_str) == Some("active") { verification.get("tier") } else { verification.get("reason") };
    let note = match key.and_then(Value::as_str) {
        Some("c") => "Your Defense Access in the Cyber Verification Program covers defensive work, such as vulnerability triage and malware analysis.",
        Some("not_assigned_but_organization_approved") => "Ask your admin for Defense Access in the Cyber Verification Program to reduce these interruptions.",
        Some("organization_not_approved") => "Ask your admin to apply to the Cyber Verification Program to reduce these interruptions.",
        _ => return text,
    };
    format!("{note} {text}")
}

pub(crate) fn agent_stop_note(refusing: &str, details: Option<&Value>, can_launch_agents: bool) -> String {
    let lead = if !(switch_models_on_flag() && enabled()) && armed_for(refusing, true).is_some() {
        "Safeguards stopped this agent, and automatic model switching is off."
    } else {
        "Safeguards stopped this agent."
    };
    let cyber = details.and_then(|details| details.get("category")).and_then(Value::as_str) == Some("cyber");
    let next = if cyber && can_launch_agents {
        "For a legitimate task you can start a new agent with a clearer prompt that asks for no more than it needs. The safeguards judge the content, so the same content reworded is likely to be stopped too. Otherwise pass the message above on to the user."
    } else {
        "Pass the message above on to the user."
    };
    let program = if cyber && first_party_family() && !cyber_verified(details) {
        format!(" Defense Access in the Cyber Verification Program reduces these interruptions: {CYBER_ARTICLE}")
    } else {
        String::new()
    };
    format!("{lead} {next} Don't do the agent's work yourself: safeguards cover this conversation too.{program}")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Choice {
    RetryFallback,
    EditPrompt,
    Cancelled,
}

pub(crate) fn prompt_payload(original: &str, fallback: &str, category: Option<&str>) -> Value {
    let mut payload = serde_json::json!({
        "originalModel": original,
        "fallbackModel": fallback,
        "apiRefusalCategory": category,
        "retractedMessageUuids": [],
    });
    if !first_party_family() {
        payload["guidanceText"] = "To enable automatic fallback on this provider, set `ANTHROPIC_DEFAULT_FABLE_MODEL` to your Fable model ID and `ANTHROPIC_DEFAULT_OPUS_MODEL` to your Opus 4.8 model ID.".into();
    }
    payload
}

pub(crate) async fn ask_host(payload: Value, abort: &std::sync::atomic::AtomicBool) -> Choice {
    use crate::sdk_control::host::{request_user_dialog, Dialog};
    match request_user_dialog(DIALOG_KIND, payload, None, None, abort).await {
        Some(Dialog::Completed(result)) => match result.as_str() {
            Some("retry_fallback") => Choice::RetryFallback,
            Some("edit_prompt") => Choice::EditPrompt,
            _ => Choice::Cancelled,
        },
        _ => Choice::Cancelled,
    }
}

fn compiled_routes(model: &str) -> &'static [(&'static str, &'static str)] {
    const DEFAULT: &[(&str, &str)] = &[("bio", "claude-opus-5"), ("cyber", OPUS_4_8), ("frontier_llm", "claude-opus-5")];
    const SONNET: &[(&str, &str)] = &[("cyber", "claude-sonnet-5"), ("frontier_llm", "claude-sonnet-5")];
    let id = Some(identity(model)).filter(|id| newer_sonnet(id)).unwrap_or_else(|| rules_model(model));
    match id.as_str() {
        "claude-fable-5-2" => &[("bio", "claude-opus-5"), ("cyber", OPUS_4_8), ("cryptanalysis", "claude-fable-5-1"), ("frontier_llm", "claude-opus-5")],
        "claude-opus-5-6" => &[("bio", "claude-opus-5"), ("cyber", OPUS_4_8), ("cryptanalysis", "claude-opus-5-5"), ("frontier_llm", "claude-opus-5-5")],
        "claude-opus-5-5" => &[("bio", "claude-opus-5"), ("cyber", OPUS_4_8), ("cryptanalysis", "claude-opus-5"), ("frontier_llm", "claude-opus-5")],
        "claude-opus-5" => &[("cyber", OPUS_4_8)],
        "claude-sonnet-5-6" => &[("bio", "claude-sonnet-5-5"), ("cyber", "claude-sonnet-5"), ("cryptanalysis", "claude-sonnet-5-5"), ("frontier_llm", "claude-sonnet-5")],
        "claude-sonnet-5-5" => SONNET,
        _ if first_party_family() && newer_sonnet(&id) => &[("bio", "claude-opus-5"), ("cyber", "claude-sonnet-5"), ("frontier_llm", "claude-sonnet-5")],
        _ => DEFAULT,
    }
}

fn routes(model: &str) -> Vec<(&'static str, Option<String>)> {
    let compiled = compiled_routes(model);
    model::served::refusal_routes(&identity(model), compiled)
        .unwrap_or_else(|| compiled.iter().map(|(category, target)| (*category, Some((*target).to_string()))).collect())
}

fn newer_sonnet(id: &str) -> bool {
    let Some(rest) = id.strip_prefix("claude-sonnet-") else { return false };
    let (major, minor) = rest.split_once('-').map_or((rest, None), |(major, minor)| (major, Some(minor)));
    let digits = |text: &str, max: usize| !text.is_empty() && text.len() <= max && text.bytes().all(|byte| byte.is_ascii_digit());
    if !digits(major, 1) || minor.is_some_and(|minor| !digits(minor, 2)) {
        return false;
    }
    let major: u32 = major.parse().unwrap_or(0);
    let minor: u32 = minor.map_or(0, |minor| minor.parse().unwrap_or(0));
    major > 5 || major == 5 && minor > 5
}

fn resolve(mapped: &str, armed: Option<&str>, refusing: &str, caller_checks_fit: bool) -> Option<String> {
    let tried = identity(refusing);
    if let Some(armed) = armed.filter(|armed| identity(armed) == identity(mapped) && identity(armed) != tried) {
        return Some(armed.to_string());
    }
    let id = model::info(mapped)?.id;
    let candidate = if first_party_family() { Some(held_back(id.to_string())) } else { provider_id(id) };
    let candidate = walk(candidate, false)?;
    if identity(&candidate) == tried {
        return None;
    }
    fitting(refusing, candidate, caller_checks_fit)
}

pub(crate) fn route(refusing: &str, armed: &str, refusal: &Refusal) -> Option<String> {
    route_with_fit(refusing, armed, refusal, false)
}

fn route_with_fit(refusing: &str, armed: &str, refusal: &Refusal, caller_checks_fit: bool) -> Option<String> {
    let category = refusal.category();
    if let Some(category) = category.as_deref() {
        if let Some((_, mapped)) = routes(refusing).into_iter().find(|(name, _)| *name == category) {
            return mapped.and_then(|mapped| resolve(&mapped, Some(armed), refusing, caller_checks_fit));
        }
    }
    let catch_all = crate::env_registry::env_tri("CLAUDE_CODE_REFUSAL_FALLBACK_CATCH_ALL").unwrap_or(false);
    (catch_all && identity(armed) != identity(refusing)).then(|| armed.to_string())
}

fn fable_env(model: &str) -> bool {
    crate::runtime_env::var("ANTHROPIC_DEFAULT_FABLE_MODEL")
        .ok()
        .filter(|value| !value.is_empty())
        .is_some_and(|value| model::canonical(&value) == model::canonical(model))
}

fn fable_like(model: &str) -> bool {
    let lower = model.to_ascii_lowercase();
    identity(model).starts_with("claude-fable-") || lower == "fable" || lower == "fable[1m]" || fable_env(model)
}

fn display_name(model: &str) -> String {
    model::display(model).unwrap_or_else(|| model.to_string())
}

const AUP: &str = "https://www.anthropic.com/legal/aup";

const CYBER_ARTICLE: &str = "https://support.claude.com/en/articles/14604842-real-time-cyber-safeguards-on-claude";

fn article(model: &str) -> &'static str {
    if identity(model) == "claude-opus-5" {
        "https://support.claude.com/en/articles/16049681"
    } else if fable_like(model) {
        "https://support.claude.com/en/articles/15363606"
    } else {
        "https://support.claude.com/en/articles/8106465"
    }
}

fn feedback_available() -> bool {
    ["DISABLE_FEEDBACK_COMMAND", "DISABLE_BUG_COMMAND"].iter().all(|name| config::env_flag(name) != Some(true))
        && !config::essential_traffic_only()
        && crate::policy_limits::allowed("allow_product_feedback")
}

fn learn_more(model: &str) -> String {
    let url = article(model);
    if feedback_available() {
        format!("Send feedback with /feedback or learn more: {url}")
    } else {
        format!("You can learn more: {url}")
    }
}

fn details(category: Option<&str>) -> String {
    let Some(category) = category else { return String::new() };
    let mut kept = String::new();
    let mut units = 0;
    for c in category.chars().filter(|c| !matches!(c, '`' | '[' | ']')) {
        units += c.len_utf16();
        if units > 255 {
            break;
        }
        kept.push(c);
    }
    if kept.is_empty() { String::new() } else { format!("\n\nDetails: `[{kept}]`") }
}

fn broad_note(category: Option<&str>) -> Option<&'static str> {
    match category? {
        "bio" => Some("Our intentionally broad safeguards allow us to deliver more capabilities faster, but can sometimes flag legitimate biology tasks."),
        "cyber" => Some("Our intentionally broad safeguards allow us to deliver more capabilities faster, but can sometimes flag legitimate coding and cybersecurity tasks."),
        _ => None,
    }
}

const SONNET_CATEGORIES: [&str; 1] = ["cyber"];
const SONNET_RECOVERY: [&str; 1] = ["frontier_llm"];

fn sonnet(model: &str) -> bool {
    model::info(&identity(model)).is_some_and(|row| row.family == "sonnet")
}

fn first_time(model: &str, category: Option<&str>, name: &str) -> Option<String> {
    let category = category?;
    let sonnet = sonnet(model);
    if fable_like(model) || !(sonnet || matches!(rules_model(model).as_str(), "claude-opus-5-5" | "claude-opus-5-6")) || sonnet && !SONNET_CATEGORIES.contains(&category) {
        return None;
    }
    let on = if sonnet { " on a Sonnet model" } else { "" };
    let tail = match category {
        "cyber" => ", which can sometimes flag non-cybersecurity work",
        "bio" => ", which can sometimes flag biology-research-adjacent work",
        "frontier_llm" => "",
        _ => return None,
    };
    Some(format!(
        "You may be seeing this for the first time{on}: {name} is more capable and has stronger safeguards as a result{tail}. We're improving these safeguards to reduce the amount of incorrectly flagged messages."
    ))
}

fn flagged_session(name: &str, model: &str, category: Option<&str>, suffix: &str) -> Option<String> {
    first_time(model, category, name).map(|note| format!("{name}'s safeguards flagged this session{suffix}. {note}"))
}

fn lead(name: &str, model: &str, category: Option<&str>) -> String {
    flagged_session(name, model, category, "").unwrap_or_else(|| match broad_note(category) {
        Some(note) => format!("{name}'s safeguards flagged this message. {note}"),
        None => format!("{name}'s safeguards flagged this message. This sometimes happens with safe, normal conversations."),
    })
}

fn switched_line(model: &str, fallback_name: &str, category: Option<&str>) -> String {
    let recovery = category.is_some_and(|category| {
        first_time(model, Some(category), "").is_some() || sonnet(model) && SONNET_RECOVERY.contains(&category)
    });
    if recovery && !fable_like(model) {
        format!("{fallback_name} is answering instead, or you can edit and retry with {}.", display_name(model))
    } else {
        format!("Switched to {fallback_name}.")
    }
}

pub(crate) fn fallback_notice(original: &str, fallback: &str, category: Option<&str>) -> String {
    format!(
        "{} {} {}{}",
        lead(&display_name(original), original, category),
        switched_line(original, &display_name(fallback), category),
        learn_more(original),
        details(category)
    )
}

pub(crate) fn local_fallback_notice(original: &str, fallback: &str, category: Option<&str>) -> String {
    format!(
        "{} This response was generated by {} instead. Your session model is unchanged. {}{}",
        lead(&display_name(original), original, category),
        display_name(fallback),
        learn_more(original),
        details(category)
    )
}

pub(crate) fn retry_notice(model: &str) -> String {
    format!("{}'s safeguards stopped the response above \u{b7} continuing once with that noted", display_name(model))
}

pub(crate) const RETRY_NUDGE: &str = "Your response above was stopped by a safety classifier \u{2014} this is not a tool or API error. The rest of it was withheld, and tool calls in it that had not finished did not run. Do not produce that content again, even reworded.";

fn stopped_response(interrupted: bool, disclose: bool) -> std::borrow::Cow<'static, str> {
    if !interrupted && !disclose {
        return RETRY_NUDGE.into();
    }
    let mut text = RETRY_NUDGE.to_owned();
    if interrupted {
        text.push_str(" Exception: a tool call whose result reads \"Interrupted\" was already running when the response was stopped; it may have partially or fully completed.");
    }
    if disclose {
        text.push_str(" Assume the stop was right. Tell the person that an automated safety check stopped the response and don't guess why it happened.");
        if interrupted {
            text.push_str(" You can still check how far the interrupted call got.");
        }
    }
    text.into()
}

pub(crate) fn retry_nudge(model: &str, refusal: &Refusal<'_>, produced: bool, visible: bool, interrupted: bool) -> std::borrow::Cow<'static, str> {
    let disclose = produced && crate::model::has_capability(model, "refusal_retry_accepts_stop") == Some(true)
        && !(matches!(refusal.category().as_deref(), Some("bio" | "frontier_llm"))
            && !visible && crate::model::has_capability(model, "refusal_retry_spares_bio_llm") == Some(true));
    stopped_response(interrupted, disclose)
}

#[test]
fn stopped_response_distinguishes_interruption_and_disclosure() {
    let base = "Your response above was stopped by a safety classifier — this is not a tool or API error. The rest of it was withheld, and tool calls in it that had not finished did not run. Do not produce that content again, even reworded.";
    let exception = " Exception: a tool call whose result reads \"Interrupted\" was already running when the response was stopped; it may have partially or fully completed.";
    let disclosure = " Assume the stop was right. Tell the person that an automated safety check stopped the response and don't guess why it happened.";
    assert_eq!(stopped_response(false, false), base);
    assert_eq!(stopped_response(true, false), format!("{base}{exception}"));
    assert_eq!(stopped_response(false, true), format!("{base}{disclosure}"));
    assert_eq!(stopped_response(true, true), format!("{base}{exception}{disclosure} You can still check how far the interrupted call got."));
}

pub(crate) fn removed_calls<'a>(names: impl Iterator<Item = &'a str>) -> Option<String> {
    let mut tools = Vec::new();
    for name in names {
        let mcp = name.strip_prefix("mcp__");
        let label = mcp.map_or(name, |name| name.split_once("__").map_or("", |(server, _)| server));
        let label = if !(1..=64).contains(&label.len()) || !label.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-')) {
            "another tool".to_string()
        } else if mcp.is_some() { format!("{label} tool") } else { label.to_string() };
        if !tools.contains(&label) { tools.push(label); }
    }
    (!tools.is_empty()).then(|| format!("Part of an earlier response was removed after these tools had started: {}. The calls and their results are not in this conversation, but their effects may remain. Check the current state before repeating that work.", tools.join(", ")))
}

#[test]
fn removed_calls_omits_unstarted_and_collapses_server_names() {
    assert_eq!(removed_calls(std::iter::empty()), None);
    assert_eq!(removed_calls(["Read", "mcp__docs__get", "mcp__docs__set", "</bad>"].into_iter()).unwrap(),
        "Part of an earlier response was removed after these tools had started: Read, docs tool, another tool. The calls and their results are not in this conversation, but their effects may remain. Check the current state before repeating that work.");
}

fn printable_id(id: Option<&str>) -> Option<&str> {
    id.filter(|id| (1..=255).contains(&id.len()) && id.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-'))
}

pub(crate) fn refusal_error(refusing: &str, refusal: &Refusal, message_id: Option<&str>) -> String {
    let category = refusal.category();
    let category = category.as_deref();
    let print = !crate::transcript::interactive();
    let text = if target(refusing).is_some() {
        let name = display_name(refusing);
        let next = if print {
            "Try rephrasing the request in a new session or change your model."
        } else {
            "Double press esc to edit your last message, or try a different model with /model."
        };
        let more = with_verification(if print { format!("Learn more: {}", article(refusing)) } else { learn_more(refusing) }, refusal.details);
        let session = flagged_session(&name, refusing, category, &format!(" ({AUP})"));
        let flagged = session.clone().unwrap_or_else(|| match broad_note(category) {
            Some(note) => format!("{name}'s safeguards flagged this message ({AUP}). {note}"),
            None => format!("{name}'s safeguards flagged this message ({AUP}). This sometimes happens with safe, normal conversations."),
        });
        let which = if session.is_some() { "your last" } else { "this" };
        format!("API Error: {flagged} MikMik can't respond to {which} message with {name}.\n\n{next}\n\n{more}")
    } else if category == Some("cyber") && first_party_family() {
        let more = with_verification(if print || !feedback_available() {
            format!("Learn more: {CYBER_ARTICLE}")
        } else {
            format!("Send feedback with /feedback or learn more: {CYBER_ARTICLE}")
        }, refusal.details);
        format!(
            "API Error: {}'s safeguards flagged this message. Our intentionally broad safeguards allow us to deliver more capabilities faster, but can sometimes flag legitimate cybersecurity work. {more}",
            display_name(refusing)
        )
    } else {
        let more = if print || !feedback_available() {
            format!("Learn more: {AUP}")
        } else {
            format!("Send feedback with /feedback or learn more: {AUP}")
        };
        format!("API Error: {} can't help with this. Start a new session to continue.\n\n{more}", display_name(refusing))
    };
    let mut ids = String::new();
    if let Some(id) = printable_id(refusal.request_id.as_deref()) {
        ids.push_str(&format!("\n\nRequest ID: {id}"));
    }
    if let Some(id) = printable_id(message_id) {
        ids.push_str(&format!("\n\nMessage ID: {id}"));
    }
    format!("{text}{}{ids}", details(category))
}

const MAX_FALLBACKS: u8 = 2;

#[derive(Default)]
pub(crate) struct Turn {
    fallbacks: u8,
    first_request_id: Option<String>,
    retry_spent: bool,
}

pub(crate) enum Next {
    Fallback { model: String, stamp: Stamp },
    Retry,
    Stop,
}

impl Turn {
    pub(crate) fn arm(&self, model: &str, main_thread: bool, agent_thread: bool) -> Option<String> {
        if self.fallbacks >= MAX_FALLBACKS {
            return None;
        }
        armed_with_fit(model, main_thread, agent_thread, true)
    }

    pub(crate) fn next(&mut self, model: &str, armed: Option<&str>, refusal: &Refusal) -> Next {
        if let Some(target) = armed.and_then(|armed| route_with_fit(model, armed, refusal, true)) {
            self.fallbacks += 1;
            if self.first_request_id.is_none() {
                self.first_request_id = refusal.request_id.clone();
            }
            let mut stamp = refusal.stamp(model);
            stamp.original_request_id = self.first_request_id.clone();
            return Next::Fallback { model: target, stamp };
        }
        if self.retry_spent || crate::env_registry::env_bool("CLAUDE_CODE_DISABLE_REFUSAL_RETRY") {
            return Next::Stop;
        }
        self.retry_spent = true;
        Next::Retry
    }
}

static HEADER_LATCH: std::sync::Mutex<Option<Option<String>>> = std::sync::Mutex::new(None);

pub(crate) fn note_main_fallback(category: Option<&str>, request_id: Option<&str>) {
    if category != Some("cyber") {
        return;
    }
    let mut latch = HEADER_LATCH.lock().unwrap_or_else(|error| error.into_inner());
    let origin = latch.get_or_insert(None);
    if origin.is_none() {
        *origin = request_id.map(str::to_string);
    }
}

pub(crate) fn latched_headers() -> Vec<(&'static str, String)> {
    let latch = HEADER_LATCH.lock().unwrap_or_else(|error| error.into_inner()).clone();
    let Some(origin) = latch else { return Vec::new() };
    let mut headers = vec![("x-is-refusal-fallback", "true".to_string())];
    if let Some(origin) = origin.filter(|origin| printable(origin)) {
        headers.push(("x-cc-fallback-latched-by", origin));
    }
    headers
}

struct ModelLatch {
    fallback: String,
    previous: Option<String>,
    was_pinned: bool,
}

static MODEL_LATCH: parking_lot::Mutex<Option<ModelLatch>> = parking_lot::const_mutex(None);

pub(crate) fn latch_model(fallback: &str, previous: Option<String>, current: &str, was_pinned: bool) {
    let mut latch = MODEL_LATCH.lock();
    match latch.as_mut() {
        Some(held) if crate::model::same_model(&held.fallback, current) => held.fallback = fallback.to_string(),
        _ => *latch = Some(ModelLatch { fallback: fallback.to_string(), previous, was_pinned }),
    }
}

pub(crate) fn unlatch_model() {
    MODEL_LATCH.lock().take();
}

pub(crate) fn switched_from(current: &str) -> Option<Option<String>> {
    MODEL_LATCH.lock().as_ref().filter(|held| crate::model::same_model(&held.fallback, current)).map(|held| held.previous.clone())
}

pub(crate) fn take_model_latch(current: &str) -> Option<(Option<String>, bool)> {
    MODEL_LATCH.lock().take().filter(|held| crate::model::same_model(&held.fallback, current)).map(|held| (held.previous, held.was_pinned))
}

pub(crate) const SWITCHED_LEAD: &str = "automatically switched from ";
pub(crate) const SWITCHED_TAIL: &str = " after a message was flagged \u{2014} run /model to switch back";

pub(crate) fn switched_note(previous: &str) -> String {
    format!("{SWITCHED_LEAD}{previous}{SWITCHED_TAIL}")
}

#[cfg(test)]
mod tests {
    use super::{agent_stop_note, first_party_family, newer_sonnet, CYBER_ARTICLE};

    #[test]
    fn a_caller_is_told_to_retry_narrowly_or_tell_the_user_after_safeguards_stop_an_agent() {
        let tail = "Don't do the agent's work yourself: safeguards cover this conversation too.";
        assert_eq!(
            agent_stop_note("acme-model", Some(&serde_json::json!({"category": "bio"})), true),
            format!("Safeguards stopped this agent. Pass the message above on to the user. {tail}"),
        );
        let program = if first_party_family() { format!(" Defense Access in the Cyber Verification Program reduces these interruptions: {CYBER_ARTICLE}") } else { String::new() };
        let cyber = serde_json::json!({"category": "cyber"});
        assert_eq!(
            agent_stop_note("acme-model", Some(&cyber), true),
            format!("Safeguards stopped this agent. For a legitimate task you can start a new agent with a clearer prompt that asks for no more than it needs. The safeguards judge the content, so the same content reworded is likely to be stopped too. Otherwise pass the message above on to the user. {tail}{program}"),
        );
        assert_eq!(
            agent_stop_note("acme-model", Some(&cyber), false),
            format!("Safeguards stopped this agent. Pass the message above on to the user. {tail}{program}"),
        );
    }

    #[test]
    fn cryptanalysis_refusals_step_back_once_with_the_original_request() {
        let details = serde_json::json!({"category": "cryptanalysis"});
        let refusal = super::Refusal { details: Some(&details), request_id: Some("req_first".into()) };
        for (from, to) in [("claude-fable-5-2", "claude-fable-5-1"), ("claude-opus-5-5", "claude-opus-5")] {
            let mut turn = super::Turn::default();
            let armed = turn.arm(from, true, false);
            let super::Next::Fallback { model, stamp } = turn.next(from, armed.as_deref(), &refusal) else {
                panic!("did not switch from {from}");
            };
            assert_eq!(super::identity(&model), to);
            assert_eq!(stamp.from_model, from);
            assert_eq!(stamp.category.as_deref(), Some("cryptanalysis"));
            assert_eq!(stamp.original_request_id.as_deref(), Some("req_first"));
            let notice = super::fallback_notice(from, &model, stamp.category.as_deref());
            assert!(notice.contains(&super::display_name(to)));
            let armed = turn.arm(&model, true, false);
            assert!(!matches!(turn.next(&model, armed.as_deref(), &refusal), super::Next::Fallback { .. }));
        }
    }

    #[test]
    fn only_sonnets_past_5_5_take_the_sonnet_cyber_route() {
        assert!(newer_sonnet("claude-sonnet-6"));
        assert!(newer_sonnet("claude-sonnet-5-6"));
        assert!(newer_sonnet("claude-sonnet-5-10"));
        assert!(!newer_sonnet("claude-sonnet-5-5"));
        assert!(!newer_sonnet("claude-sonnet-5"));
        assert!(!newer_sonnet("claude-sonnet-4-6"));
        assert!(!newer_sonnet("claude-sonnet-6-100"));
        assert!(!newer_sonnet("claude-sonnet-6-20260101"));
        assert!(!newer_sonnet("claude-opus-6"));
    }
}
