use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use serde_json::{json, Value};

const ALIASES: [&str; 3] = ["fable", "opus", "sonnet"];

pub fn rank(model: &str) -> Option<u8> {
    let model = crate::model::served::predecessor(model).unwrap_or(model);
    Some(match crate::model::canonical(model).as_str() {
        "claude-haiku-4-5" => 1,
        "claude-sonnet-4-6" => 2,
        "claude-opus-4-6" => 3,
        "claude-haiku-5-5" | "claude-sonnet-5" => 4,
        "claude-opus-4-7" | "claude-opus-4-8" => 5,
        "claude-sonnet-5-5" => 6,
        "claude-sonnet-5-6" => 7,
        "claude-opus-5" | "claude-opus-5-5" | "claude-opus-5-6" => 8,
        "claude-fable-5" | "claude-mythos-5" => 9,
        "claude-fable-5-1" | "claude-mythos-5-1" => 10,
        "claude-fable-5-2" | "claude-mythos-5-2" => 11,
        _ => return None,
    })
}

fn unchecked() -> bool {
    crate::env_registry::env_bool("CLAUDE_CODE_ENABLE_EXPERIMENTAL_ADVISOR_TOOL")
}

pub fn supports(main: &str) -> bool {
    unchecked() || rank(main).is_some()
}

fn strong_enough(model: &str) -> bool {
    unchecked() || rank(model).is_some_and(|rank| rank >= 2)
}

pub(crate) fn capable(main: &str, advisor: &str) -> bool {
    unchecked() || !matches!((rank(main), rank(advisor)), (Some(main), Some(advisor)) if main > advisor)
}

pub(crate) fn launch_consent_text(model: &str, headless: bool) -> String {
    format!(
        "{} Run {}{} to review and enable.",
        consent_lead(model),
        consent_command(model),
        if headless { " in an interactive session" } else { "" }
    )
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum StatusNotice {
    Consent(String),
    On,
    Pairing,
}

impl StatusNotice {
    pub(crate) fn state(&self) -> &'static str {
        match self {
            StatusNotice::Consent(_) => "consent",
            StatusNotice::On => "on",
            StatusNotice::Pairing => "pairing",
        }
    }

    pub(crate) fn text(&self) -> &str {
        match self {
            StatusNotice::Consent(text) => text,
            StatusNotice::On => "Advisor Tool (experimental) is on and may use more tokens · /advisor",
            StatusNotice::Pairing => "Advisor will not activate on the main model (advisor is less capable); subagents may still use it and may use more tokens · /advisor",
        }
    }
}

pub(crate) fn status_notice(main: &str) -> Option<StatusNotice> {
    if !crate::config::advisor_tool_enabled() || !supports(main) {
        return None;
    }
    let advisor = model_id(&crate::config::advisor_model()?);
    if !valid(&advisor) {
        return consent_pending(&advisor)
            .then(|| StatusNotice::Consent(format!("{} Run {} to review and enable.", consent_lead(&advisor), consent_command(&advisor))));
    }
    Some(if capable(main, &advisor) { StatusNotice::On } else { StatusNotice::Pairing })
}

pub fn model_id(setting: &str) -> String {
    let setting = setting.trim();
    let id = crate::requested_model_id(setting);
    ["[1m]", "[2m]", "[1M]", "[2M]"].iter().fold(id, |id, suffix| id.replace(suffix, ""))
}

pub fn valid(model: &str) -> bool {
    crate::model::access::allowed(model) && !crate::fable_consent::needs_prompt(model) && strong_enough(model)
}

pub fn consent_pending(model: &str) -> bool {
    crate::fable_consent::needs_prompt(model)
        && crate::model::access::allowed(model)
        && !crate::fable_consent::request_blocked(model)
        && strong_enough(model)
}

pub fn offered() -> Vec<&'static str> {
    ALIASES.into_iter().filter(|alias| { let id = model_id(alias); valid(&id) || consent_pending(&id) }).collect()
}

pub fn label(model: &str) -> String {
    crate::prompt::model_display_name(&model_id(model))
}

fn same(a: &str, b: &str) -> bool {
    crate::model::canonical(&model_id(a)) == crate::model::canonical(&model_id(b))
}

fn credit_name(model: &str) -> String {
    let display = label(model);
    let family = display.split(' ').next().unwrap_or_default();
    if matches!(family, "Fable" | "Opus" | "Sonnet" | "Haiku" | "Mythos") { display } else { "Fable".to_string() }
}

fn consent_lead(model: &str) -> String {
    format!("{} as the advisor bills to usage credits, which need to be set up for your account.", credit_name(model))
}

fn consent_command(model: &str) -> String {
    let name = credit_name(model);
    let alias = name.split(' ').next().unwrap_or_default().to_lowercase();
    if crate::model::family_alias(&alias).is_none() {
        return "/model".to_string();
    }
    let id = model_id(model).to_ascii_lowercase();
    let untrailed = crate::model::canonical(&id) == id;
    if untrailed && !crate::fable_consent::needs_prompt(&model_id(&alias)) && crate::fable_consent::needs_prompt(&id) {
        format!("/model {id}")
    } else {
        format!("/model {alias}")
    }
}

pub fn setup_text(model: &str, terminal: bool) -> String {
    format!(
        "{} Run {}{} to review and enable, then set it as the advisor.",
        consent_lead(model),
        consent_command(model),
        if terminal { " in an interactive terminal session" } else { "" }
    )
}

static UNRANKED_WARNED: AtomicBool = AtomicBool::new(false);

fn resolve(setting: Option<&str>, main: &str) -> Option<String> {
    if !crate::config::advisor_tool_enabled() {
        return None;
    }
    let advisor = model_id(setting.filter(|setting| !setting.trim().is_empty())?);
    if !supports(main) {
        if !crate::transcript::interactive() && !UNRANKED_WARNED.swap(true, Ordering::SeqCst) {
            eprintln!("Warning: Advisor disabled \u{2014} base model '{main}' has no advisor rank in the model catalog. Switch to a public model alias (opus, sonnet, fable) or set CLAUDE_CODE_ENABLE_EXPERIMENTAL_ADVISOR_TOOL=1.");
        }
        return None;
    }
    (valid(&advisor) && capable(main, &advisor)).then_some(advisor)
}

fn advises(advisor: &str, main: &str) -> bool {
    crate::config::advisor_tool_enabled() && valid(advisor) && supports(main) && capable(main, advisor)
}

#[derive(Clone, Debug)]
struct Held {
    model: Option<String>,
    via_tool_change: bool,
}

type Key = (Arc<str>, Option<Arc<str>>);

static HELD: parking_lot::Mutex<Vec<(Key, Held)>> = parking_lot::Mutex::new(Vec::new());

fn key(session: &str) -> Key {
    (Arc::from(session), crate::agent::running_agent())
}

pub fn reset(session: &str) {
    let key = key(session);
    HELD.lock().retain(|(entry, _)| *entry != key);
}

#[derive(Clone, Debug)]
pub struct Declared {
    pub model: String,
    pub deferred: bool,
    pub active: bool,
}

pub fn declare(session: Option<&str>, main: &str, auxiliary: bool) -> Option<Declared> {
    let ride = crate::api::mid_conv_tool_changes(main);
    let setting = crate::config::advisor_model();
    let current = || resolve(setting.as_deref(), main);
    let held = match session {
        None => Held { model: current(), via_tool_change: ride },
        Some(session) => {
            let key = key(session);
            let mut table = HELD.lock();
            match table.iter_mut().find(|(entry, _)| *entry == key) {
                Some((_, held)) => match (held.model.is_none() && ride).then(current).flatten() {
                    Some(model) => {
                        let added = Held { model: Some(model), via_tool_change: true };
                        if !auxiliary {
                            *held = added.clone();
                        }
                        added
                    }
                    None => held.clone(),
                },
                None => {
                    let held = Held { model: current(), via_tool_change: ride };
                    if !auxiliary {
                        table.push((key, held.clone()));
                    }
                    held
                }
            }
        }
    };
    let model = held.model?;
    if !advises(&model, main) {
        return None;
    }
    if held.via_tool_change && ride {
        let active = current().is_some();
        return Some(Declared { model, deferred: true, active });
    }
    Some(Declared { model, deferred: false, active: true })
}

pub fn entry(declared: &Declared, tool_change_header: bool, inline_tool: bool) -> Option<Value> {
    let deferred = declared.deferred && tool_change_header && inline_tool;
    if declared.deferred && !declared.active && !deferred {
        return None;
    }
    let mut entry = json!({ "type": "advisor_20260301", "name": "advisor", "model": declared.model });
    if deferred {
        entry["defer_loading"] = json!(true);
    }
    Some(entry)
}

const RESTORED: &str = "The advisor tool is available; the advisor instructions announced earlier apply.";
const WITHDRAWN: &str = "The advisor tool is no longer available; disregard the earlier advisor instructions.";

fn change(messages: &[crate::api::Message], active: bool) -> Option<&'static str> {
    let mut full = false;
    let mut available = false;
    for message in messages.iter().filter(|message| message.role != "assistant") {
        for block in &message.content {
            let crate::api::ContentBlock::Text { text, .. } = block else { continue };
            if message.role != "system" && !text.starts_with("<system-reminder>") { continue; }
            for section in text.split("\n\n") {
                let section = section.trim_start_matches("<system-reminder>\n");
                if section == "# Advisor Tool" {
                    full = true;
                    available = true;
                } else if section.starts_with(WITHDRAWN) {
                    available = false;
                } else if section.starts_with(RESTORED) {
                    available = true;
                }
            }
        }
    }
    if active == available { return None; }
    Some(if !active { WITHDRAWN } else if full { RESTORED } else { crate::prompt::ADVISOR_TOOL_NOTE })
}

pub fn added_midway(messages: &[crate::api::Message], session: &str, main: &str) -> Option<&'static str> {
    if !messages.iter().any(|message| message.role == "assistant") { return None; }
    change(messages, declare(Some(session), main, false).is_some_and(|d| d.active))
}

#[test]
fn catalog_advisor_tool() {
    let mut history = vec![];
    assert_eq!(change(&history, false), None);
    history.push(crate::api::Message::system(change(&history, true).unwrap().to_owned()));
    assert_eq!(change(&history, true), None);
    assert_eq!(change(&history, false), Some("The advisor tool is no longer available; disregard the earlier advisor instructions."));
    history.push(crate::api::Message::system(WITHDRAWN.to_owned()));
    assert_eq!(change(&history, false), None);
    assert_eq!(change(&history, true), Some("The advisor tool is available; the advisor instructions announced earlier apply."));
}

fn conversation_note(session: Option<&str>, choice: Option<&str>, main: &str) -> String {
    let Some(held) = session.and_then(|session| {
        let key: Key = (Arc::from(session), None);
        HELD.lock().iter().find(|(entry, _)| *entry == key).map(|(_, held)| held.clone())
    }) else {
        return String::new();
    };
    let ride = crate::api::mid_conv_tool_changes(main);
    if held.model.is_none() && ride {
        return String::new();
    }
    if held.via_tool_change && (ride || held.model.is_some()) {
        return match (&held.model, choice) {
            (Some(model), Some(choice)) if !same(choice, model) => format!(
                "\nThe current conversation keeps {} as its advisor model until /clear or /compact, so the tool it has already declared stays unchanged; turning the advisor on or off applies right away.",
                label(model)
            ),
            _ => String::new(),
        };
    }
    let kept = held.model.as_deref();
    if kept == choice || matches!((kept, choice), (Some(kept), Some(choice)) if same(choice, kept)) {
        return String::new();
    }
    format!(
        "\nThe current conversation {} until /clear or /compact, so the prompt it has already sent stays unchanged; the new setting applies from there and in new conversations.",
        match kept {
            None => "runs without the advisor".to_string(),
            Some(model) => format!("keeps {} as its advisor", label(model)),
        }
    )
}

pub type Save<'a> = &'a dyn Fn(Option<Value>) -> anyhow::Result<()>;

pub fn set(choice: &str, main: &str, save: Option<Save>, terminal: bool, session: Option<&str>) -> String {
    let scope = if save.is_some() { "" } else { " for this session \u{2014} run /advisor in the terminal to change your default" };
    if choice == "off" {
        crate::config::set_session_advisor_model("");
        if let Some(Err(error)) = save.map(|save| save(None)) {
            return format!("Could not set advisor: {error}");
        }
        return format!("Advisor disabled{scope}{}", conversation_note(session, None, main));
    }
    let advisor = choice.trim().replace("[1m]", "").replace("[2m]", "");
    let id = model_id(&advisor);
    if !valid(&id) {
        if consent_pending(&id) {
            return setup_text(&id, terminal);
        }
        let options = offered().into_iter().chain(std::iter::once("off")).collect::<Vec<_>>().join(", ");
        return format!("{} cannot be used as an advisor. Valid options: {options}", label(&advisor));
    }
    crate::config::set_session_advisor_model(&advisor);
    if let Some(Err(error)) = save.map(|save| save(Some(Value::String(advisor.clone())))) {
        return format!("Could not set advisor: {error}");
    }
    let mut text = format!("Advisor set to {}{scope}", label(&advisor));
    if !supports(main) {
        text.push_str(&format!(
            "\nNote: the current main model ({}) does not support the advisor. It will activate when you switch to a supported main model.",
            label(main)
        ));
    } else if !capable(main, &id) {
        text.push_str(&format!(
            "\nNote: {} is less capable than the current main model ({}), so the advisor will not activate. Choose a more capable advisor, or switch to a smaller main model.",
            label(&advisor),
            label(main)
        ));
    }
    text + &conversation_note(session, Some(&advisor), main)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranks_follow_the_catalog() {
        assert_eq!(rank("claude-opus-5-5"), rank("claude-opus-5"));
        assert!(rank("claude-haiku-4-5") < rank("claude-sonnet-4-6"));
        assert_eq!(rank("gpt-4"), None);
    }

    #[test]
    fn a_deferred_advisor_switched_off_stays_declared_only_while_deferred() {
        let off = Declared { model: "claude-opus-5-5".into(), deferred: true, active: false };
        assert_eq!(entry(&off, true, true).unwrap()["defer_loading"], json!(true));
        assert!(entry(&off, false, true).is_none());
        let plain = Declared { model: "claude-opus-5-5".into(), deferred: false, active: true };
        assert!(entry(&plain, true, true).unwrap().get("defer_loading").is_none());
    }

    #[test]
    fn a_conversation_keeps_its_advisor_until_reset() {
        let session = "advisor-hold-test";
        HELD.lock().push((key(session), Held { model: Some("claude-opus-5-5".into()), via_tool_change: false }));
        let note = conversation_note(Some(session), Some("claude-sonnet-5-5"), "claude-opus-5-5");
        assert!(note.starts_with("\nThe current conversation keeps "), "{note}");
        assert!(conversation_note(Some(session), Some("claude-opus-5-5"), "claude-opus-5-5").is_empty());
        reset(session);
        assert!(conversation_note(Some(session), Some("claude-sonnet-5-5"), "claude-opus-5-5").is_empty());
    }
}
