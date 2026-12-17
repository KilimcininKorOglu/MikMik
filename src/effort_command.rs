use std::sync::atomic::{AtomicBool, Ordering};

use serde_json::json;

use crate::model::EFFORT_LEVELS;

pub const MAX_NOTE: &str =
    "May use excessive tokens resulting in long response times or overthinking. Use sparingly for the hardest tasks.";
pub const ULTRACODE_NOTE: &str = "dynamic workflows on every task";

static ULTRACODE: AtomicBool = AtomicBool::new(false);

pub fn ultracode_on() -> bool {
    ULTRACODE.load(Ordering::Relaxed)
}

pub fn set_ultracode(on: bool) {
    ULTRACODE.store(on, Ordering::Relaxed);
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Said {
    Nothing,
    Entered,
    Exited,
}

static REMINDED: std::sync::Mutex<(Said, u32)> = std::sync::Mutex::new((Said::Nothing, 0));

fn turns_between_reminders() -> u32 {
    crate::env_registry::env_int("CLAUDE_CODE_JUNIPER_SUNDIAL").map_or(10, |turns| u32::try_from(turns).unwrap_or(u32::MAX))
}

static TYPED: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

pub fn note_typed_prompt(text: &str) {
    *TYPED.lock().unwrap_or_else(|error| error.into_inner()) = Some(text.to_string());
}

pub fn suppress_keyword_request() {
    *TYPED.lock().unwrap_or_else(|error| error.into_inner()) = None;
}

pub fn keyword_trigger_enabled() -> bool {
    crate::config::skills_settings_shared(&std::env::current_dir().unwrap_or_default())
        .get("workflowKeywordTriggerEnabled")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(true)
}

fn keyword_request(typed: Option<&str>) -> Option<(serde_json::Value, String)> {
    let typed = typed?;
    (keyword_trigger_enabled() && !crate::ultrathink::typed_ultracode(typed).is_empty()).then(|| {
        (
            serde_json::json!({"type": "workflow_keyword_request"}),
            "The user included the keyword \"ultracode\", opting this turn into multi-agent orchestration \u{2014} use the Workflow tool to fulfill the request.".to_string(),
        )
    })
}

pub fn autoload_trigger(reminders: &[(serde_json::Value, String)]) -> bool {
    reminders.iter().any(|(attachment, _)| {
        attachment["type"] == "workflow_keyword_request"
            || (attachment["type"] == "ultra_effort_enter" && attachment["reminderType"] == "full")
    })
}

pub fn autoload_texts(
    bare: bool,
    cwd: &std::path::Path,
    tools: &[crate::api::ToolDef],
    earlier: &[crate::api::Message],
) -> Option<(String, String)> {
    const NAME: &str = "workflow-authoring";
    if bare || !crate::tools::workflows_enabled() || crate::runtime_env::var("CLAUDE_CODE_ENTRYPOINT").as_deref() == Ok("local-agent") {
        return None;
    }
    let off = crate::config::skills_settings_shared(cwd)
        .get("skillOverrides")
        .and_then(|overrides| overrides.get(NAME))
        .and_then(serde_json::Value::as_str)
        .is_some_and(|mode| matches!(mode, "off" | "user-invocable-only"));
    if off || !tools.iter().any(|tool| tool.name == "Skill") {
        return None;
    }
    let body = crate::skills::bundled_body(NAME)?.to_string();
    let loaded = earlier.iter().flat_map(|message| &message.content).any(|block| {
        matches!(block, crate::api::ContentBlock::Text { text, .. } if *text == body)
    });
    if loaded {
        return None;
    }
    Some((format!("<command-message>{NAME}</command-message>\n<command-name>{NAME}</command-name>\n<skill-format>true</skill-format>"), body))
}

pub fn ultracode_reminders(model: &str) -> Vec<(serde_json::Value, String)> {
    if !crate::tools::workflows_enabled() {
        return Vec::new();
    }
    let typed = TYPED.lock().unwrap_or_else(|error| error.into_inner()).take();
    let mut owed: Vec<(serde_json::Value, String)> = keyword_request(typed.as_deref()).into_iter().collect();
    owed.extend(standing_reminders(model));
    let cwd = std::env::current_dir().unwrap_or_default();
    owed.extend(size_guideline_change(&cwd));
    owed
}

fn workflow_size(value: Option<&serde_json::Value>) -> Option<&'static str> {
    let value = value?.as_str()?;
    ["unrestricted", "small", "medium", "large"].into_iter().find(|size| *size == value)
}

pub fn size_guideline_setting(cwd: &std::path::Path) -> Option<&'static str> {
    crate::config::load_settings(cwd, None, None, false)
        .per_source
        .iter()
        .rev()
        .find_map(|(_, source)| workflow_size(source.get("workflowSizeGuideline")))
        .or_else(|| workflow_size(crate::config::read_global_root().get("workflowSizeGuideline")))
}

fn configured_size_guideline(cwd: &std::path::Path) -> (&'static str, bool) {
    match size_guideline_setting(cwd) {
        Some(size) => (size, false),
        None if crate::oauth::load().and_then(|stored| stored.subscription_type).as_deref() == Some("pro") => ("small", true),
        None => ("medium", true),
    }
}

static SESSION_START_SIZE: std::sync::OnceLock<(&'static str, bool)> = std::sync::OnceLock::new();

pub(crate) fn session_start_size_guideline(cwd: &std::path::Path) -> (&'static str, bool) {
    *SESSION_START_SIZE.get_or_init(|| configured_size_guideline(cwd))
}

fn size_with_count(size: &str) -> String {
    match size {
        "small" => "small \u{2014} keep workflows under 5 agents".to_string(),
        "medium" => "medium \u{2014} keep workflows under 10 agents".to_string(),
        "large" => "large \u{2014} keep workflows under 50 agents".to_string(),
        other => other.to_string(),
    }
}

const SIZE_GUIDELINE_NOTE: &str = "This is a guideline, not a hard limit \u{2014} follow it unless the user's prompt calls for a different scale.";

const GUIDELINE_MARK: &str = "\n\nThis session has the default workflow size guideline:";
const GUIDELINE_END: &str = "\"Dynamic workflow size\" in /config.";

pub fn with_size_guideline(description: &str, cwd: &std::path::Path) -> String {
    let Some(start) = description.find(GUIDELINE_MARK) else { return description.to_string() };
    let end = description[start..].find(GUIDELINE_END).map_or(description.len(), |at| start + at + GUIDELINE_END.len());
    let (size, is_default) = session_start_size_guideline(cwd);
    let paragraph = if size == "unrestricted" {
        String::new()
    } else {
        let lead = if is_default { "This session has the default workflow size guideline:" } else { "A workflow size guideline is configured for this session:" };
        let tail = if is_default { " The user can raise or remove it with \"Dynamic workflow size\" in /config." } else { "" };
        format!("\n\n{lead} {}. {SIZE_GUIDELINE_NOTE}{tail}", size_with_count(size))
    };
    format!("{}{paragraph}{}", &description[..start], &description[end..])
}

static ANNOUNCED_SIZE: std::sync::Mutex<Option<&'static str>> = std::sync::Mutex::new(None);

fn size_change_text(size: &str) -> String {
    if size == "unrestricted" {
        return "Workflow size is now unrestricted \u{2014} no size guideline applies.".to_string();
    }
    format!("The workflow size guideline for this session changed: {}. {SIZE_GUIDELINE_NOTE}", size_with_count(size))
}

fn size_guideline_change(cwd: &std::path::Path) -> Option<(serde_json::Value, String)> {
    let start = session_start_size_guideline(cwd).0;
    let now = configured_size_guideline(cwd).0;
    let mut announced = ANNOUNCED_SIZE.lock().unwrap_or_else(|error| error.into_inner());
    if now == announced.unwrap_or(start) {
        return None;
    }
    *announced = Some(now);
    Some((json!({"type": "workflow_size_guideline_change", "size": now}), size_change_text(now)))
}

fn exit_reminder() -> (serde_json::Value, String) {
    (
        json!({"type": "ultra_effort_exit"}),
        "Ultracode is off \u{2014} the Workflow tool's standard opt-in rule applies again.".to_string(),
    )
}

fn compact_exit(said: Said, active: bool) -> Option<(serde_json::Value, String)> {
    (said != Said::Nothing && !active).then(exit_reminder)
}

pub(crate) fn compacted_ultracode(model: &str) -> Option<(serde_json::Value, String)> {
    let said = REMINDED.lock().unwrap_or_else(|error| error.into_inner()).0;
    compact_exit(said, ultracode_on() && ultracode_available(model))
}

fn standing_reminders(model: &str) -> Vec<(serde_json::Value, String)> {
    let active = ultracode_on() && ultracode_available(model);
    let Ok(mut state) = REMINDED.lock() else { return Vec::new() };
    if active {
        if state.0 != Said::Entered {
            *state = (Said::Entered, 0);
            return vec![(
                serde_json::json!({"type": "ultra_effort_enter", "reminderType": "full"}),
                "Ultracode is on: optimize for the most exhaustive, correct answer \u{2014} not the fastest or cheapest. Use the Workflow tool on every substantive task; token cost is not a constraint. See the **Ultracode** section and quality patterns in the workflow authoring reference. Solo only on conversational/trivial turns.".to_string(),
            )];
        }
        // AVi counts the completed user messages after the preceding
        // attachment, before the current prompt is appended to that history.
        if state.1 >= turns_between_reminders() {
            state.1 = 0;
            return vec![(
                serde_json::json!({"type": "ultra_effort_enter", "reminderType": "sparse"}),
                "Ultracode is still on \u{2014} use the Workflow tool; see the Ultracode section of the workflow authoring reference.".to_string(),
            )];
        }
        state.1 += 1;
        return Vec::new();
    }
    if state.0 == Said::Entered {
        *state = (Said::Exited, 0);
        return vec![exit_reminder()];
    }
    Vec::new()
}

/// A level that managed settings lock keeps ultracode off (2.1.346
/// `apply_flag_settings`: "effort is fixed in this session, which keeps
/// ultracode off").
pub fn ultracode_available(model: &str) -> bool {
    crate::model::supports_xhigh(model) && locked(model).is_none()
}

pub fn describe(level: &str) -> String {
    match level {
        "low" => "Quick, straightforward implementation with minimal overhead".into(),
        "medium" => "Balanced approach with standard implementation and testing".into(),
        "high" => "Comprehensive implementation with extensive testing and documentation".into(),
        "xhigh" => "Deeper reasoning than high, just below maximum (on supported models)".into(),
        "max" => format!("Maximum capability with deepest reasoning. {MAX_NOTE}"),
        _ => "Balanced approach with standard implementation and testing".into(),
    }
}

fn usage_row(level: &str) -> &'static str {
    match level {
        "low" => "Quick, straightforward implementation",
        "medium" => "Balanced approach with standard testing",
        "high" => "Comprehensive implementation with extensive testing",
        "xhigh" => "Extended reasoning with thorough analysis (on supported models)",
        _ => "Maximum capability with deepest reasoning (on supported models)",
    }
}

/// The levels /effort offers: every level up to the cap, whether or not the
/// model takes it.
pub fn levels(model: &str) -> &'static [&'static str] {
    &EFFORT_LEVELS[..stops(model)]
}

pub fn options(model: &str) -> String {
    let ultracode = if ultracode_available(model) { ", ultracode [on|off]" } else { "" };
    format!("{}, auto{ultracode}", levels(model).join(", "))
}

pub fn usage(model: &str) -> String {
    let ultracode = ultracode_available(model);
    let levels = levels(model);
    let mut text = format!(
        "Usage: /effort [{}|auto{}]\n\nEffort levels:\n",
        levels.join("|"),
        if ultracode { "|ultracode [on|off]" } else { "" }
    );
    for level in levels {
        text.push_str(&format!("- {level}: {}\n", usage_row(level)));
    }
    text.push_str("- auto: Use the default effort level for your model");
    if ultracode {
        text.push_str(&format!("\n\nUltracode (any effort level, this session only):\n- ultracode [on|off]: {ULTRACODE_NOTE}"));
    }
    text
}

#[derive(Debug, PartialEq, Eq)]
pub enum Named {
    Auto,
    Level(&'static str),
}

pub fn name(arg: &str) -> Option<Named> {
    let lower = arg.trim().to_lowercase();
    if lower == "auto" || lower == "unset" {
        return Some(Named::Auto);
    }
    let lower = if lower == "med" { "medium".to_string() } else { lower };
    EFFORT_LEVELS.iter().find(|level| **level == lower).map(|level| Named::Level(level))
}

fn ultracode_arg(arg: &str) -> Option<bool> {
    let mut words = arg.split_whitespace();
    if words.next()? != "ultracode" {
        return None;
    }
    match (words.next(), words.next()) {
        (None, _) | (Some("on"), None) => Some(true),
        (Some("off"), None) => Some(false),
        _ => None,
    }
}

/// `CLAUDE_CODE_EFFORT_LEVEL` as the session reads it: `Some(None)` for
/// `auto` or `unset`, `Some(Some(_))` for a level or an integer, `None` when
/// it is empty or names neither.
pub fn env_override() -> Option<Option<String>> {
    let raw = crate::runtime_env::var("CLAUDE_CODE_EFFORT_LEVEL").ok().filter(|value| !value.is_empty())?;
    env_effort(&raw)
}

/// The variable is matched as typed, lower-cased but not trimmed: a level,
/// `med`, `auto`/`unset`, else the integer a leading run of digits makes.
fn env_effort(raw: &str) -> Option<Option<String>> {
    let lower = raw.to_lowercase();
    if lower == "auto" || lower == "unset" {
        return Some(None);
    }
    let level = if lower == "med" { "medium" } else { lower.as_str() };
    if let Some(level) = EFFORT_LEVELS.iter().find(|known| **known == level) {
        return Some(Some((*level).to_string()));
    }
    leading_integer(&lower).map(Some)
}

/// `parseInt(text, 10)` written back as a string: leading white space, an
/// optional sign, then at least one digit; the rest is ignored.
fn leading_integer(text: &str) -> Option<String> {
    let text = text.trim_start_matches(crate::session_title::js_space);
    let (negative, rest) = match text.as_bytes().first() {
        Some(b'-') => (true, &text[1..]),
        Some(b'+') => (false, &text[1..]),
        _ => (false, text),
    };
    let digits = &rest[..rest.find(|c: char| !c.is_ascii_digit()).unwrap_or(rest.len())];
    if digits.is_empty() {
        return None;
    }
    let digits = digits.trim_start_matches('0');
    Some(match (digits.is_empty(), negative) {
        (true, _) => "0".to_string(),
        (false, true) => format!("-{digits}"),
        (false, false) => digits.to_string(),
    })
}

#[derive(Debug, PartialEq, Eq)]
pub enum Update {
    Level(String),
    Auto,
    Ultracode(bool),
}

pub struct Reply {
    pub message: String,
    pub update: Option<Update>,
}

fn message(text: impl Into<String>) -> Reply {
    Reply { message: text.into(), update: None }
}

fn rank(level: &str) -> Option<usize> {
    crate::model::EFFORT_LEVELS.iter().position(|known| *known == level)
}

/// One settings file's maxEffortLevel for a model: a modelSettings entry for
/// it replaces the top-level value ("max" exempts the model).
fn file_cap(source: &serde_json::Value, canonical: &str) -> Option<usize> {
    let entry = source.get("modelSettings").and_then(|value| value.as_object()).and_then(|models| {
        models
            .iter()
            .filter(|(key, _)| crate::model::canonical(key) == canonical)
            .filter_map(|(_, value)| value.get("maxEffortLevel").and_then(|level| level.as_str()))
            .filter_map(rank)
            .min()
    });
    entry.or_else(|| source.get("maxEffortLevel").and_then(|level| level.as_str()).and_then(rank))
}

/// The lowest maxEffortLevel across settings files, or across the named ones.
fn settings_cap_in(sources: &[(String, serde_json::Value)], only: Option<&[&str]>, canonical: &str) -> Option<usize> {
    sources
        .iter()
        .filter(|(name, _)| only.is_none_or(|only| only.contains(&name.as_str())))
        .filter_map(|(_, source)| file_cap(source, canonical))
        .min()
}

/// The organization's per-model cap from the model access list.
fn org_cap(model: &str) -> Option<usize> {
    if !matches!(crate::tips::provider(), "firstParty" | "gateway") {
        return None;
    }
    let canonical = crate::model::canonical(model);
    let root = crate::config::read_global_root();
    root.get("modelAccessCache")?
        .as_array()?
        .iter()
        .filter(|entry| entry.get("entitled").and_then(|value| value.as_bool()).is_some())
        .find(|entry| entry.get("apiName").and_then(|name| name.as_str()).is_some_and(|name| crate::model::canonical(name) == canonical))
        .and_then(|entry| entry.get("maxEffortLevel").and_then(|level| level.as_str()))
        .and_then(rank)
}

fn below_max(at: &usize) -> bool {
    *at + 1 < EFFORT_LEVELS.len()
}

pub fn cap(model: &str) -> Option<&'static str> {
    let canonical = crate::model::canonical(model);
    settings_cap_in(&crate::config::settings_sources(), None, &canonical)
        .into_iter()
        .chain(org_cap(model))
        .min()
        .filter(below_max)
        .map(|at| EFFORT_LEVELS[at])
}

/// The settings files whose lower maxEffortLevel still holds a locked level.
const LOCK_CAP_SOURCES: [&str; 2] = ["policySettings", "flagSettings"];

/// `lockedEffortLevel`, read from managed settings only.
fn lock_in(sources: &[(String, serde_json::Value)]) -> Option<&'static str> {
    sources
        .iter()
        .rev()
        .filter(|(name, _)| name == "policySettings")
        .find_map(|(_, source)| source.get("lockedEffortLevel")?.as_str())
        .and_then(|level| EFFORT_LEVELS.iter().copied().find(|known| *known == level))
}

/// A locked level held to the lowest managed or --settings maxEffortLevel.
fn held_lock(lock: &'static str, lock_cap: Option<usize>) -> &'static str {
    match (rank(lock), lock_cap) {
        (Some(at), Some(cap)) if at > cap => EFFORT_LEVELS[cap],
        _ => lock,
    }
}

/// The level managed settings lock for this model, before caps and what the
/// model supports; none on a model without effort.
pub fn locked(model: &str) -> Option<&'static str> {
    if !crate::model::supports_effort(model) {
        return None;
    }
    crate::config::with_settings_sources(lock_in)
}

/// The level a lock runs at: it applies instead of /effort, --effort,
/// `CLAUDE_CODE_EFFORT_LEVEL`, effortLevel and the effort of skills and
/// agents; only a lower maxEffortLevel in managed settings or --settings
/// holds it, and a model without the level runs at the nearest it has.
pub fn locked_level(model: &str) -> Option<String> {
    if !crate::model::supports_effort(model) {
        return None;
    }
    let sources = crate::config::settings_sources();
    let lock = lock_in(&sources)?;
    let held = held_lock(lock, settings_cap_in(&sources, Some(&LOCK_CAP_SOURCES[..]), &crate::model::canonical(model)));
    Some(crate::model::clamp_effort(model, held))
}

pub fn fixed_note(model: &str) -> Option<String> {
    locked_level(model).map(|level| format!("Effort is set to {level} by your organization"))
}

const FIXED_SUFFIX: &str = " \u{b7} effort is fixed";

/// The model-switch suffix while a lock overrides a level the session or
/// `CLAUDE_CODE_EFFORT_LEVEL` names (2.1.337 `wen`).
pub fn switch_note(model: &str, explicit: Option<&str>) -> Option<&'static str> {
    let locked = locked(model)?;
    let explicit = explicit.filter(|level| EFFORT_LEVELS.contains(level)).map(str::to_string);
    [explicit, env_override().flatten()].iter().flatten().any(|level| level != locked).then_some(FIXED_SUFFIX)
}

/// What a session sends with `CLAUDE_CODE_EFFORT_LEVEL` at `auto` or `unset`:
/// no effort, unless a maxEffortLevel setting or an organization cap below
/// `high` holds the model, which then runs at its default held to the cap
/// (2.1.346 changelog; claude-code.d.ts 345→346 @9366).
pub fn unset_level(model: &str) -> Option<String> {
    if !crate::model::supports_effort(model) {
        return None;
    }
    if let Some(locked) = locked_level(model) {
        return Some(locked);
    }
    let canonical = crate::model::canonical(model);
    let set = settings_cap_in(&crate::config::settings_sources(), None, &canonical).is_some_and(|at| below_max(&at));
    let org = org_cap(model).is_some_and(|at| Some(at) < rank("high"));
    (set || org).then(|| crate::model::effort::fit(model, &crate::model::default_effort(model)))
}

pub fn stops(model: &str) -> usize {
    cap(model).and_then(rank).map_or(crate::model::EFFORT_LEVELS.len(), |at| at + 1)
}

pub fn cap_hides_levels(model: &str) -> bool {
    cap(model).and_then(rank).is_some_and(|at| (at + 1..crate::model::EFFORT_LEVELS.len()).any(|index| {
        let level = crate::model::EFFORT_LEVELS[index];
        match level {
            "xhigh" => crate::model::supports_xhigh(model),
            "max" => crate::model::supports_effort(model),
            _ => true,
        }
    }))
}

pub const CAP_NOTE: &str = "Higher effort levels are capped by your settings or organization.";

pub fn org_default(model: &str) -> Option<(&'static str, bool)> {
    if crate::tips::provider() != "firstParty" {
        return None;
    }
    let root = crate::config::read_global_root();
    let cache = root.get("orgModelDefaultCache")?.as_object()?;
    let name = cache.get("name")?.as_str()?;
    cache.get("updated_at")?.as_str()?;
    cache.get("data_source")?.as_str()?;
    cache.get("override_user_selection")?.as_bool()?;
    let level = rank(cache.get("default_effort_level")?.as_str()?)?;
    let same = crate::model::canonical(&crate::agent::resolve_model_alias(name.trim()))
        == crate::model::canonical(&crate::agent::resolve_model_alias(model.trim()));
    same.then(|| (crate::model::EFFORT_LEVELS[level], cache.get("override_user_effort").and_then(|value| value.as_bool()) == Some(true)))
}

pub fn org_note(model: &str) -> Option<String> {
    let mut parts: Vec<String> = Vec::new();
    if cap_hides_levels(model) {
        parts.push(CAP_NOTE.to_string());
    }
    if let Some((level, overrides)) = org_default(model) {
        let level = cap(model).and_then(rank).filter(|at| rank(level).is_some_and(|found| found > *at)).map_or(level, |at| crate::model::EFFORT_LEVELS[at]);
        parts.push(if overrides {
            format!("Your organization starts new sessions on this model at {level} effort.")
        } else {
            format!("Your organization's default effort for this model is {level}.")
        });
    }
    (!parts.is_empty()).then(|| parts.join(" "))
}

fn savable(level: &str) -> bool {
    matches!(level, "low" | "medium" | "high" | "xhigh")
}

pub fn persist(model: &str, level: Option<&str>) -> Result<(), String> {
    let key = model.trim_end_matches("[1m]").to_string();
    crate::config::transact_user_settings(|object| {
        crate::config::set_path_in(object, &["modelSettings", &key, "effortLevel"], level.map(|level| json!(level)));
        Ok(())
    })
    .map_err(|error| error.to_string())
}

/// The session effort an /effort update leaves running: a level held to the
/// cap and the model, or for `auto` the model's default held the same way.
pub fn running_level(model: &str, update: &Update) -> Option<String> {
    match update {
        Update::Level(level) => Some(crate::model::effort::fit(model, level)),
        Update::Auto => Some(crate::model::effort::fit(model, &crate::model::default_effort(model))),
        Update::Ultracode(_) => None,
    }
}

const HELP: [&str; 3] = ["help", "-h", "--help"];

/// /effort outside the interactive UI (2.1.337 `sIc`): help, then a locked
/// level's note, then usage for no argument, else the change.
pub fn print_command(args: &str, model: &str, effort: &std::sync::Mutex<String>) -> String {
    let arg = args.trim();
    if HELP.contains(&arg) {
        return usage(model);
    }
    if let Some(note) = fixed_note(model) {
        return note;
    }
    if arg.is_empty() {
        let ultracode = if ultracode_available(model) { "|ultracode [on|off]" } else { "" };
        return format!("Usage: /effort <{}|auto{ultracode}>", levels(model).join("|"));
    }
    let stays = effort.lock().unwrap_or_else(|error| error.into_inner()).clone();
    let reply = apply(arg, model, true, &stays);
    match &reply.update {
        Some(Update::Ultracode(on)) => set_ultracode(*on),
        Some(update) => {
            if let Some(level) = running_level(model, update) {
                *effort.lock().unwrap_or_else(|error| error.into_inner()) = level;
            }
        }
        None => {}
    }
    reply.message
}

pub fn apply(arg: &str, model: &str, as_default: bool, stays: &str) -> Reply {
    if let Some(note) = fixed_note(model) {
        return message(note);
    }
    let arg = arg.trim();
    if let Some(named) = name(arg) {
        return match named {
            Named::Auto => auto(model, as_default),
            Named::Level(level) => level_reply(arg, level, model, as_default),
        };
    }
    if let Some(on) = ultracode_arg(&arg.to_lowercase()) {
        return ultracode(on, model, stays);
    }
    message(format!("Unknown option: {arg}. Options: {}", options(model)))
}

fn auto(model: &str, as_default: bool) -> Reply {
    let saved = if as_default { persist(model, None) } else { Ok(()) };
    if let Err(error) = saved {
        return message(format!("Couldn't set effort level: {error}"));
    }
    let scope = if as_default { "" } else { " (this session only)" };
    if let Some(forced) = env_override().flatten() {
        let name = crate::runtime_env::var("CLAUDE_CODE_EFFORT_LEVEL").unwrap_or(forced);
        let head = if as_default { "Cleared effort from settings, but" } else { "Effort set to auto for this session, but" };
        return Reply {
            message: format!("{head} CLAUDE_CODE_EFFORT_LEVEL={name} still controls this session"),
            update: Some(Update::Auto),
        };
    }
    Reply { message: format!("Effort level set to auto{scope}"), update: Some(Update::Auto) }
}

fn level_reply(typed: &str, asked: &'static str, model: &str, as_default: bool) -> Reply {
    let level: &'static str = match cap(model).and_then(rank) {
        Some(at) if rank(asked).is_some_and(|found| found > at) => crate::model::EFFORT_LEVELS[at],
        _ => asked,
    };
    let capped = level != asked;
    let save = savable(level) && as_default && !capped;
    if save {
        if let Err(error) = persist(model, Some(level)) {
            return message(format!("Couldn't set effort level: {error}"));
        }
    }
    if let Some(forced) = env_override() {
        if forced.as_deref() != Some(level) {
            let name = crate::runtime_env::var("CLAUDE_CODE_EFFORT_LEVEL").unwrap_or_default();
            let text = if !savable(level) {
                format!("Not applied: CLAUDE_CODE_EFFORT_LEVEL={name} overrides effort this session, and {level} is session-only (nothing saved)")
            } else {
                format!("CLAUDE_CODE_EFFORT_LEVEL={name} overrides this session \u{2014} clear it and {level} takes over")
            };
            return Reply { message: text, update: Some(Update::Level(level.to_string())) };
        }
    }
    let scope = if save { " (saved as your default for new sessions)" } else { " (this session only)" };
    if capped {
        return Reply {
            message: format!(
                "Effort '{asked}' exceeds the cap for {model} set by your settings or organization; set to '{level}' instead{scope}: {}",
                describe(level)
            ),
            update: Some(Update::Level(level.to_string())),
        };
    }
    let _ = typed;
    Reply {
        message: format!("Set effort level to {level}{scope}: {}", describe(level)),
        update: Some(Update::Level(level.to_string())),
    }
}

fn ultracode(on: bool, model: &str, stays: &str) -> Reply {
    if !ultracode_available(model) {
        return message(format!(
            "Ultracode isn't available on {}. Options: {}",
            crate::prompt::model_display_name(model),
            options(model)
        ));
    }
    let text = if on {
        format!("Ultracode on (this session only): {ULTRACODE_NOTE}. Effort stays {stays}.")
    } else {
        format!("Ultracode off. Effort stays {stays}.")
    };
    Reply { message: text, update: Some(Update::Ultracode(on)) }
}

/// `/effort current`: `CLAUDE_CODE_EFFORT_LEVEL` names the level before the
/// session's own choice; auto reports the default held to the cap.
pub fn current(model: &str, explicit: Option<&str>) -> String {
    let ultracode = if ultracode_on() && ultracode_available(model) { " \u{b7} Ultracode on" } else { "" };
    let env = env_override();
    let explicit = match &env {
        Some(forced) => forced.as_deref(),
        None => explicit,
    };
    match explicit {
        Some(level) => format!("Current effort level: {level} ({}){ultracode}", describe(level)),
        None => format!(
            "Effort level: auto (currently {}){ultracode}",
            crate::model::effort::fit(model, &crate::model::default_effort(model))
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn levels_and_aliases_parse() {
        assert_eq!(name("MED"), Some(Named::Level("medium")));
        assert_eq!(name("unset"), Some(Named::Auto));
        assert_eq!(name("ultracode"), None);
    }

    #[test]
    fn compaction_reasserts_an_exit_even_when_the_previous_turn_already_announced_it() {
        assert!(compact_exit(Said::Nothing, false).is_none());
        assert!(compact_exit(Said::Entered, true).is_none());
        for said in [Said::Entered, Said::Exited] {
            let restored = compact_exit(said, false).unwrap();
            assert_eq!(restored.0["type"], "ultra_effort_exit");
            assert!(!autoload_trigger(&[restored]));
        }
    }

    #[test]
    fn ultracode_takes_on_or_off_alone() {
        assert_eq!(ultracode_arg("ultracode"), Some(true));
        assert_eq!(ultracode_arg("ultracode off"), Some(false));
        assert_eq!(ultracode_arg("ultracode on now"), None);
    }

    fn sources(list: &[(&str, serde_json::Value)]) -> Vec<(String, serde_json::Value)> {
        list.iter().map(|(name, value)| ((*name).to_string(), value.clone())).collect()
    }

    #[test]
    fn the_variable_reads_levels_auto_and_integers_as_typed() {
        assert_eq!(env_effort("AUTO"), Some(None));
        assert_eq!(env_effort("Unset"), Some(None));
        assert_eq!(env_effort("Med"), Some(Some("medium".into())));
        assert_eq!(env_effort("MAX"), Some(Some("max".into())));
        assert_eq!(env_effort(" high"), None, "a padded level is not a level, and holds no digits");
        assert_eq!(env_effort("auto "), None);
        assert_eq!(env_effort("12000"), Some(Some("12000".into())));
        assert_eq!(env_effort(" 007tokens"), Some(Some("7".into())));
        assert_eq!(env_effort("-0"), Some(Some("0".into())));
        assert_eq!(env_effort("-25"), Some(Some("-25".into())));
        assert_eq!(env_effort("0x10"), Some(Some("0".into())));
        assert_eq!(env_effort("extreme"), None);
        assert_eq!(env_effort("+"), None);
    }

    #[test]
    fn a_model_entry_replaces_the_files_cap_and_the_lowest_file_wins() {
        let list = sources(&[
            ("userSettings", json!({"maxEffortLevel": "low", "modelSettings": {"claude-opus-4-6": {"maxEffortLevel": "max"}}})),
            ("projectSettings", json!({"maxEffortLevel": "high"})),
            ("policySettings", json!({"maxEffortLevel": "xhigh"})),
        ]);
        assert_eq!(settings_cap_in(&list, None, "claude-opus-4-6"), rank("high"), "\"max\" exempts the model in the user file");
        assert_eq!(settings_cap_in(&list, None, "claude-sonnet-4-6"), rank("low"));
        assert_eq!(settings_cap_in(&list, Some(&LOCK_CAP_SOURCES[..]), "claude-sonnet-4-6"), rank("xhigh"));
    }

    #[test]
    fn only_managed_settings_lock_the_level() {
        assert_eq!(lock_in(&sources(&[("userSettings", json!({"lockedEffortLevel": "low"}))])), None);
        assert_eq!(lock_in(&sources(&[("flagSettings", json!({"lockedEffortLevel": "low"}))])), None);
        assert_eq!(lock_in(&sources(&[("policySettings", json!({"lockedEffortLevel": "max"}))])), Some("max"));
        assert_eq!(lock_in(&sources(&[("policySettings", json!({"lockedEffortLevel": "extreme"}))])), None);
        assert_eq!(lock_in(&sources(&[("policySettings", json!({"lockedEffortLevel": 3}))])), None);
    }

    #[test]
    fn a_lower_managed_or_flag_cap_holds_a_lock_and_others_do_not() {
        let list = sources(&[
            ("userSettings", json!({"maxEffortLevel": "low"})),
            ("flagSettings", json!({"maxEffortLevel": "medium"})),
            ("policySettings", json!({"lockedEffortLevel": "xhigh", "maxEffortLevel": "high"})),
        ]);
        let lock = lock_in(&list).unwrap();
        assert_eq!(held_lock(lock, settings_cap_in(&list, Some(&LOCK_CAP_SOURCES[..]), "claude-opus-4-6")), "medium");
        assert_eq!(held_lock("low", rank("high")), "low", "a cap above the lock leaves it");
        assert_eq!(held_lock("high", None), "high");
    }

    #[test]
    fn unknown_options_list_what_the_model_takes() {
        assert_eq!(
            apply("foo", "claude-haiku-5-5", true, "medium").message,
            "Unknown option: foo. Options: low, medium, high, xhigh, max, auto, ultracode [on|off]"
        );
    }
}
