use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use serde_json::{Map, Value};

use crate::env_registry::Getter;
use crate::model_catalog::{self, Entry};

const LADDER_PROVIDERS: [&str; 3] = ["bedrock", "vertex", "foundry"];

const REFUSAL_WINDOW: Duration = Duration::from_secs(600);

const TIERS: [(&str, &[&str]); 3] = [
    ("sonnet", &["ANTHROPIC_DEFAULT_SONNET_MODEL"]),
    ("opus", &["ANTHROPIC_DEFAULT_OPUS_MODEL"]),
    ("haiku", &["ANTHROPIC_SMALL_FAST_MODEL", "ANTHROPIC_DEFAULT_HAIKU_MODEL"]),
];

#[derive(Default)]
struct State {
    refused: HashMap<String, Instant>,
    unproven: HashMap<String, Instant>,
    answered: HashSet<String>,
    configured: HashSet<String>,
    chain_step_downs: HashSet<String>,
    former_heads: HashSet<String>,
}

static STATE: LazyLock<Mutex<State>> = LazyLock::new(Mutex::default);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ladder {
    pub provider: &'static str,
    pub tier: &'static str,
    pub env_var: &'static str,
    pub rungs: Vec<String>,
}

fn base(model: &str) -> &str {
    let len = model.len();
    if len >= 4 && model[len - 4..].eq_ignore_ascii_case("[1m]") {
        &model[..len - 4]
    } else {
        model
    }
}

fn suffix(model: &str) -> &str {
    &model[base(model).len()..]
}

fn key(model: &str) -> String {
    crate::model::canonical(base(model))
}

fn same(a: &str, b: &str) -> bool {
    key(a) == key(b)
}

pub fn disabled() -> bool {
    crate::env_registry::env_bool("CLAUDE_CODE_NO_MODEL_FALLBACK")
        || crate::env_registry::env_bool("CLAUDE_CODE_DISABLE_MODEL_ACCESS_FALLBACK")
}

fn substitution_disabled() -> bool {
    crate::env_registry::env_bool("CLAUDE_CODE_NO_MODEL_FALLBACK")
}

struct Inputs<'a> {
    provider: &'static str,
    env: Getter<'a>,
    /// The version that a tier's name runs.
    default: &'a dyn Fn(&str) -> Option<&'static str>,
    overrides: &'a Map<String, Value>,
    pinned_tier: Option<&'static str>,
    retired: &'a dyn Fn(&str) -> bool,
    unavailable: &'a dyn Fn(&str) -> bool,
}

fn probe_wrote(env: Getter<'_>, var: &str, value: &str) -> bool {
    probe_variable(var).and_then(|probe| crate::env_registry::env_str_in(env, probe)).as_deref() == Some(value)
}

pub(crate) fn set_probed_default(var: &str, model: &str) {
    crate::runtime_env::set_var(var, model);
    if let Some(probe) = probe_variable(var) {
        crate::runtime_env::set_var(probe, model);
    }
}

fn picker_pin_in(family: &str, env: Getter<'_>) -> Option<String> {
    let var = format!("ANTHROPIC_DEFAULT_{}_MODEL", family.to_ascii_uppercase());
    let value = env(&var)?;
    let model = value.trim();
    if model.is_empty() || probe_wrote(env, &var, model) {
        return None;
    }
    Some(if model.len() == value.len() { value } else { model.to_string() })
}

pub(super) fn picker_pin(family: &str) -> Option<String> {
    picker_pin_in(family, &|name| crate::runtime_env::var(name).ok())
}

fn tier_of_model(model: &str) -> Option<&'static str> {
    model_catalog::key_for(base(model)).and_then(model_catalog::tier_of)
}

fn rung_id(entry: &Entry) -> String {
    entry.id.to_string()
}

fn overridden(entry: &Entry, overrides: &Map<String, Value>) -> Option<String> {
    [entry.first_party, entry.id]
        .iter()
        .find_map(|id| overrides.get(*id).and_then(Value::as_str).filter(|target| !target.is_empty()))
        .map(str::to_string)
}

fn build(inputs: &Inputs<'_>) -> Vec<Ladder> {
    let mut defaults = Vec::new();
    for (tier, vars) in TIERS {
        let Some(key) = (inputs.default)(tier)
            .and_then(model_catalog::by_id)
            .map(|entry| entry.key)
        else {
            return Vec::new();
        };
        defaults.push((tier, vars, key));
    }
    let mut ladders = Vec::new();
    for (tier, vars, default_key) in defaults {
        let Some(default) = model_catalog::by_key(default_key) else { continue };
        if overridden(default, inputs.overrides).is_some() {
            continue;
        }
        let pinned = vars.iter().any(|var| {
            let Some(value) = crate::env_registry::env_str_in(inputs.env, var) else { return false };
            if probe_wrote(inputs.env, var, &value) {
                return false;
            }
            tier_of_model(&value).is_none_or(|other| other == tier)
        });
        if pinned || inputs.pinned_tier == Some(tier) {
            continue;
        }
        if default.on(inputs.provider).is_none() {
            continue;
        }
        let head = rung_id(default);
        let older: Vec<&Entry> = model_catalog::older_in_tier(default_key, tier, false)
            .into_iter()
            .filter_map(model_catalog::by_key)
            .collect();
        // Nothing older than a retired model is offered.
        let cut = older
            .iter()
            .position(|entry| entry.on(inputs.provider).is_some() && (inputs.retired)(&rung_id(entry)))
            .unwrap_or(older.len());
        let older = &older[..cut];
        let last = older.iter().position(|entry| {
            overridden(entry, inputs.overrides).is_some_and(|target| !(inputs.unavailable)(&target))
        });
        let mut rungs = Vec::new();
        if !(inputs.unavailable)(&head) {
            rungs.push(head);
        }
        for entry in &older[..last.unwrap_or(older.len())] {
            let id = rung_id(entry);
            if entry.on(inputs.provider).is_none() || overridden(entry, inputs.overrides).is_some() || (inputs.unavailable)(&id) {
                continue;
            }
            rungs.push(id);
        }
        if let Some(last) = last {
            rungs.push(rung_id(older[last]));
        }
        if !rungs.is_empty() {
            ladders.push(Ladder { provider: inputs.provider, tier, env_var: vars[vars.len() - 1], rungs });
        }
    }
    ladders
}

pub fn ladders() -> Vec<Ladder> {
    let Some(&provider) = LADDER_PROVIDERS.iter().find(|provider| **provider == crate::tips::provider()) else {
        return Vec::new();
    };
    let overrides = super::access::classifier_overrides();
    let pinned_tier = user_setting().or_else(super::access::env_default).and_then(|model| tier_of_model(&resolve(&model)));
    build(&Inputs {
        provider,
        env: &|name| crate::runtime_env::var(name).ok(),
        default: &|tier| super::provider_default(tier, provider),
        overrides: &overrides,
        pinned_tier,
        retired: &super::unknown::retired,
        unavailable: &|model| !super::access::allowed(model),
    })
}

fn locate<'a>(model: &str, ladders: &'a [Ladder]) -> Option<(&'a Ladder, usize)> {
    ladders
        .iter()
        .filter_map(|ladder| ladder.rungs.iter().position(|rung| same(rung, model)).map(|index| (ladder, index)))
        .min_by_key(|(_, index)| *index)
}

fn head(ladder: &Ladder, env: Getter<'_>) -> Option<String> {
    match crate::env_registry::env_str_in(env, ladder.env_var) {
        None => ladder.rungs.first().cloned(),
        Some(value) if probe_wrote(env, ladder.env_var, &value) => Some(value),
        Some(_) => None,
    }
}

fn is_head(model: &str, ladders: &[Ladder], env: Getter<'_>) -> bool {
    ladders.iter().any(|ladder| head(ladder, env).is_some_and(|head| same(&head, model)))
}

fn rungs_below(model: &str, ladders: &[Ladder]) -> Vec<String> {
    let Some((ladder, index)) = locate(model, ladders) else { return Vec::new() };
    ladder.rungs[index + 1..].iter().map(|rung| format!("{rung}{}", suffix(model))).collect()
}

fn open_rungs_below(model: &str, ladders: &[Ladder], now: Instant) -> Vec<String> {
    rungs_below(model, ladders).into_iter().filter(|rung| !refused_at(rung, now)).collect()
}

fn may_take(model: &str, rung: &str, below: &[String]) -> bool {
    let allowed = super::access::allowed;
    allowed(rung)
        || (!allowed(model) && !super::access::restricted() && !super::access::denied(rung) && !below.iter().any(|other| allowed(other)))
}

fn step_downs_in(model: &str, below: &[String], window: &dyn Fn(&str) -> u64, takes: &dyn Fn(&str) -> bool) -> Vec<String> {
    let own = window(model);
    let mut kept = Vec::new();
    let mut widest = 0;
    for rung in below.iter().rev().filter(|rung| takes(rung)) {
        let size = window(rung);
        if size >= own || size >= widest {
            kept.push(rung.clone());
        }
        widest = widest.max(size);
    }
    kept.reverse();
    kept
}

fn window(model: &str) -> u64 {
    crate::config::context_window(model)
}

fn user_setting() -> Option<String> {
    crate::plan_model::setting()
}

fn resolve(setting: &str) -> String {
    super::access::resolved_id(setting)
}

fn is_alias(setting: &str) -> bool {
    const ALIASES: [&str; 9] = ["sonnet", "opus", "haiku", "fable", "best", "sonnet[1m]", "opus[1m]", "fable[1m]", "opusplan"];
    ALIASES.contains(&setting) || ALIASES.contains(&base(setting))
}

fn subagent_model_names(model: &str, env: Getter<'_>) -> bool {
    let Some(named) = crate::env_registry::env_str_in(env, "CLAUDE_CODE_SUBAGENT_MODEL") else { return false };
    let lower = named.to_lowercase();
    if matches!(lower.as_str(), "inherit" | "default") || is_alias(&lower) {
        return false;
    }
    same(&resolve(&named), model)
}

fn picked_in(model: &str, setting: Option<&str>, env: Getter<'_>) -> bool {
    if subagent_model_names(model, env) {
        return true;
    }
    let Some(setting) = setting else { return false };
    let typed = setting.trim().to_lowercase();
    if typed.is_empty() || typed == "default" || is_alias(&typed) {
        return false;
    }
    let resolved = resolve(setting);
    if former_head(&resolved) && tier_of_model(&resolved) == tier_of_model(model) {
        return false;
    }
    same(&resolved, model)
}

pub fn user_pick(model: &str) -> bool {
    picked_in(model, user_setting().as_deref(), &|name| crate::runtime_env::var(name).ok())
}

fn tier_variable_names(model: &str) -> bool {
    ["ANTHROPIC_DEFAULT_FABLE_MODEL", "ANTHROPIC_DEFAULT_OPUS_MODEL", "ANTHROPIC_DEFAULT_SONNET_MODEL", "ANTHROPIC_DEFAULT_HAIKU_MODEL"]
        .iter()
        .filter_map(|var| crate::env_registry::env_str(var))
        .any(|named| base(&named).eq_ignore_ascii_case(base(model)))
}

fn newest_of_family(model: &str) -> bool {
    let lower = model.to_lowercase();
    ["sonnet", "opus", "haiku", "fable"]
        .iter()
        .find(|family| lower.contains(*family))
        .and_then(|family| super::access::newest_allowed(family))
        .is_some_and(|newest| same(&newest, model))
}

fn eligible(model: &str, ladders: &[Ladder]) -> bool {
    !disabled()
        && locate(model, ladders).is_some()
        && (is_head(model, ladders, &|name| crate::runtime_env::var(name).ok()) || former_head(model) || newest_of_family(model))
        && !user_pick(model)
}

fn former_head(model: &str) -> bool {
    STATE.lock().former_heads.contains(&key(model))
}

fn refused_head_above(entry: &str, primary: &str, ladders: &[Ladder], now: Instant) -> bool {
    former_head(entry)
        && refused_at(entry, now)
        && ladders.iter().any(|ladder| {
            ladder.rungs.iter().position(|rung| same(rung, primary)).is_some_and(|index| ladder.rungs[..index].iter().any(|rung| same(rung, entry)))
        })
}

pub fn chain(primary: &str, configured: &[String]) -> Vec<String> {
    if substitution_disabled() {
        return vec![primary.to_string()];
    }
    let ladders = ladders();
    let now = Instant::now();
    let configured: Vec<String> = configured.iter().filter(|entry| !refused_head_above(entry, primary, &ladders, now)).cloned().collect();
    {
        let mut state = STATE.lock();
        state.configured.extend(configured.iter().map(|model| key(model)));
    }
    if configured.is_empty() && eligible(primary, &ladders) {
        let below = open_rungs_below(primary, &ladders, now);
        let rungs = step_downs_in(primary, &below, &window, &|rung| may_take(primary, rung, &below));
        if !rungs.is_empty() {
            STATE.lock().chain_step_downs.extend(rungs.iter().map(|rung| key(rung)));
            return std::iter::once(primary.to_string()).chain(rungs).collect();
        }
    }
    std::iter::once(primary.to_string()).chain(configured).collect()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Next {
    Configured(String),
    Access(String),
}

pub fn classify(model: &str, next: Option<&str>) -> Option<Next> {
    let next = next?;
    if STATE.lock().configured.contains(&key(next)) {
        return Some(Next::Configured(next.to_string()));
    }
    let ladders = ladders();
    if locate(next, &ladders).is_none() {
        return (!STATE.lock().chain_step_downs.contains(&key(next))).then(|| Next::Configured(next.to_string()));
    }
    rungs_below(model, &ladders).iter().any(|rung| rung == next).then(|| Next::Access(next.to_string()))
}

fn first_party_step_down_in(
    model: &str,
    retired: &dyn Fn(&str) -> bool,
    allowed: &dyn Fn(&str) -> bool,
    window: &dyn Fn(&str) -> u64,
) -> Option<String> {
    let tag = suffix(model);
    let own = model_catalog::key_for(base(model))?;
    let family = own.trim_end_matches(|c: char| c.is_ascii_digit());
    let at = model_catalog::ENTRIES.iter().position(|entry| entry.key == own)?;
    let mut line = vec![base(model).to_string()];
    line.extend(
        model_catalog::ENTRIES[..at]
            .iter()
            .rev()
            .filter(|entry| entry.key.trim_end_matches(|c: char| c.is_ascii_digit()) == family)
            .map(|entry| entry.first_party.to_string()),
    );
    let cut = line.iter().position(|id| retired(id)).unwrap_or(line.len());
    let own_window = window(model);
    line[..cut].iter().skip(1).find_map(|id| {
        let candidate = format!("{id}{tag}");
        let wide = tag.is_empty() || crate::model::access::native_1m(id) || crate::agent::one_m_via_beta(id);
        (wide && allowed(&candidate) && window(&candidate) >= own_window).then_some(candidate)
    })
}

fn first_party_step_down(model: &str) -> Option<String> {
    if crate::tips::provider() != "firstParty" || !crate::cloud::first_party_base_url() || disabled() {
        return None;
    }
    first_party_step_down_in(model, &super::unknown::retired, &super::access::allowed, &window)
}

pub fn auto_accepts(model: &str, auto_active: bool) -> bool {
    !auto_active || crate::model::supports_auto_mode(model)
}

pub fn access_fallback(chain: &[String], index: usize, model: &str, fallbacks_set: bool, auto_active: bool) -> Option<String> {
    if index + 1 != chain.len() || !same(&chain[index], model) {
        return None;
    }
    let stepped_here = index > 0 && first_party_step_down(&chain[index - 1]).is_some_and(|stepped| same(&stepped, model));
    if !user_pick(model) && !tier_variable_names(model) && !stepped_here {
        if let Some(stepped) = first_party_step_down(model).filter(|stepped| !chain.iter().any(|entry| same(entry, stepped))) {
            return Some(stepped);
        }
    }
    if chain.len() < 2 || fallbacks_set {
        return None;
    }
    let ladders = ladders();
    let configured = STATE.lock().configured.clone();
    if !eligible(&chain[0], &ladders) || chain[1..].iter().any(|entry| configured.contains(&key(entry))) {
        return None;
    }
    let below = open_rungs_below(&chain[0], &ladders, Instant::now());
    below
        .iter()
        .find(|rung| !chain.iter().any(|entry| same(entry, rung)) && may_take(&chain[0], rung, &below) && auto_accepts(rung, auto_active))
        .cloned()
}

pub fn takes(model: &str, access: &str, tool_free: bool, auto_active: bool) -> bool {
    let below = rungs_below(model, &ladders());
    !disabled() && may_take(model, access, &below) && (tool_free || auto_accepts(access, auto_active))
}

pub fn fits(model: &str, access: &str, conversation_tokens: u64) -> bool {
    fits_in(model, access, conversation_tokens, &window)
}

fn fits_in(model: &str, access: &str, conversation_tokens: u64, window: &dyn Fn(&str) -> u64) -> bool {
    window(access) >= window(model) || conversation_tokens <= window(access)
}

pub fn on_ladder(model: &str) -> bool {
    locate(model, &ladders()).is_some()
}

pub fn ladder_provider() -> bool {
    LADDER_PROVIDERS.contains(&crate::tips::provider())
}

fn refused_at(model: &str, now: Instant) -> bool {
    STATE.lock().refused.get(&key(model)).is_some_and(|until| now < *until)
}

pub fn stepped_down_from(session: &str, model: &str) -> bool {
    refused_at(session, Instant::now())
        && !STATE.lock().configured.contains(&key(model))
        && rungs_below(session, &ladders()).iter().any(|rung| rung == model)
}

pub fn refuse(model: &str) {
    STATE.lock().refused.insert(key(model), Instant::now() + REFUSAL_WINDOW);
}

pub fn refuse_unproven(model: &str) {
    STATE.lock().unproven.insert(key(model), Instant::now() + REFUSAL_WINDOW);
}

pub fn never_answered(model: &str) -> bool {
    !STATE.lock().answered.contains(&key(model))
}

/// `conversation_tokens` is weighed only when a rung's window is smaller
/// than its head's, and then computed once.
pub fn answered_in(model: &str, auto_active: bool, conversation_tokens: &dyn Fn() -> u64) {
    let conversation = std::cell::OnceCell::new();
    let conversation_tokens = || *conversation.get_or_init(conversation_tokens);
    let now = Instant::now();
    let ladders = ladders();
    let id = key(model);
    let configured = {
        let mut state = STATE.lock();
        state.refused.remove(&id);
        state.unproven.remove(&id);
        state.answered.insert(id);
        let proven: Vec<(String, Instant)> = state
            .unproven
            .iter()
            .filter(|(head, _)| rungs_below(head, &ladders).iter().any(|rung| same(rung, model)))
            .map(|(head, until)| (head.clone(), *until))
            .collect();
        for (head, until) in proven {
            state.unproven.remove(&head);
            if now < until {
                state.refused.insert(head, now + REFUSAL_WINDOW);
            }
        }
        !state.configured.is_empty()
    };
    if disabled() || configured {
        return;
    }
    let env = |name: &str| crate::runtime_env::var(name).ok();
    let refused = |rung: &str| refused_at(rung, now);
    let skipped = |rung: &str, head: &str| skipped_for(rung, head, &ladders, &conversation_tokens, now);
    let accepts = |rung: &str| auto_accepts(rung, auto_active);
    let mut moved = false;
    for ladder in &ladders {
        for (index, _) in ladder.rungs.iter().enumerate().filter(|(_, rung)| same(rung, model)) {
            let Some(head) = tier_move_in(ladder, index, suffix(model), &env, &refused, &skipped, &accepts) else { continue };
            let rung = &ladder.rungs[index];
            STATE.lock().former_heads.insert(key(&head));
            set_probed_default(ladder.env_var, rung);
            moved = true;
        }
    }
    if moved {
        crate::skills::debug_log_line(&format!(
            "[model-access] now using {model} as its tier's default: every newer model of the tier was refused, is not allowed, or was skipped because of its context window"
        ));
    }
}

fn probe_variable(var: &str) -> Option<&'static str> {
    match var {
        "ANTHROPIC_DEFAULT_SONNET_MODEL" => Some("CLAUDE_CODE_3P_PROBE_WROTE_SONNET_DEFAULT"),
        "ANTHROPIC_DEFAULT_OPUS_MODEL" => Some("CLAUDE_CODE_3P_PROBE_WROTE_OPUS_DEFAULT"),
        "ANTHROPIC_DEFAULT_HAIKU_MODEL" => Some("CLAUDE_CODE_3P_PROBE_WROTE_HAIKU_DEFAULT"),
        _ => None,
    }
}

fn skipped_for(rung: &str, head: &str, ladders: &[Ladder], conversation_tokens: &dyn Fn() -> u64, now: Instant) -> bool {
    let tagged = format!("{}{}", base(rung), suffix(head));
    let left_out = !refused_at(&tagged, now) && {
        let below = open_rungs_below(head, ladders, now);
        !step_downs_in(head, &below, &window, &|other| may_take(head, other, &below)).contains(&tagged)
    };
    left_out || (window(&tagged) < window(head) && conversation_tokens() > window(&tagged))
}

fn tier_move_in(
    ladder: &Ladder,
    index: usize,
    tag: &str,
    env: Getter<'_>,
    refused: &dyn Fn(&str) -> bool,
    skipped: &dyn Fn(&str, &str) -> bool,
    accepts: &dyn Fn(&str) -> bool,
) -> Option<String> {
    let rung = ladder.rungs.get(index)?;
    if index == 0 || !accepts(rung) {
        return None;
    }
    let head = head(ladder, env)?;
    let at = ladder.rungs.iter().position(|other| same(other, &head))?;
    if at >= index {
        return None;
    }
    let head_tagged = format!("{head}{tag}");
    if skipped(rung, &head_tagged) {
        return None;
    }
    let blocked = ladder.rungs[at..index].iter().enumerate().any(|(offset, other)| !refused(other) && (offset == 0 || !skipped(other, &head_tagged)));
    (!blocked).then_some(head)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env<'a>(pairs: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
        move |name| pairs.iter().find(|(key, _)| *key == name).map(|(_, value)| value.to_string())
    }

    fn ladders_on(provider: &'static str, pairs: &[(&str, &str)], overrides: &Map<String, Value>, retired: &dyn Fn(&str) -> bool) -> Vec<Ladder> {
        let get = env(pairs);
        let default = |tier: &str| model_catalog::alias_default(tier, model_catalog::catalog_provider(provider));
        build(&Inputs { provider, env: &get, default: &default, overrides, pinned_tier: None, retired, unavailable: &|_| false })
    }

    #[test]
    fn bedrock_ladders_start_at_each_tier_default_and_stop_at_a_retired_model() {
        let none = Map::new();
        let retired = |id: &str| id == "claude-opus-4-1";
        let ladders = ladders_on("bedrock", &[], &none, &retired);
        let opus = ladders.iter().find(|ladder| ladder.tier == "opus").unwrap();
        assert_eq!(opus.rungs, ["claude-opus-5-6", "claude-opus-5-5", "claude-opus-5", "claude-opus-4-8", "claude-opus-4-7", "claude-opus-4-6", "claude-opus-4-5"]);
        assert_eq!(opus.env_var, "ANTHROPIC_DEFAULT_OPUS_MODEL");
        let sonnet = ladders.iter().find(|ladder| ladder.tier == "sonnet").unwrap();
        assert_eq!(sonnet.rungs[0], "claude-sonnet-5-6");
        let haiku = ladders.iter().find(|ladder| ladder.tier == "haiku").unwrap();
        assert_eq!(haiku.env_var, "ANTHROPIC_DEFAULT_HAIKU_MODEL");
        assert_eq!(haiku.rungs[0], "claude-haiku-4-5");
    }

    #[test]
    fn a_session_fallback_does_not_hide_the_other_versions_in_the_picker() {
        let pins = [("ANTHROPIC_DEFAULT_OPUS_MODEL", "claude-opus-4-7"), ("CLAUDE_CODE_3P_PROBE_WROTE_OPUS_DEFAULT", "claude-opus-4-7")];
        let fallback = env(&pins);
        let explicit = env(&pins[..1]);
        for provider in LADDER_PROVIDERS {
            let choices = |get: Getter<'_>| super::super::third_party_picker::Lineup {
                provider, serves: &|key| matches!(key, "opus55" | "opus47" | "opus46"),
                pinned: &|family| picker_pin_in(family, get),
                custom: &|family| super::super::PickerRow { value: family.into(), label: family.into(), desc: String::new(), disabled: false, overflow: false },
                haiku_alias: "haiku", region: None, one_m: false,
            }.rows().into_iter().map(|row| row.value).collect::<Vec<_>>();
            assert_eq!(choices(&fallback), ["claude-opus-5-5", "claude-opus-4-7", "claude-opus-4-6"]);
            assert!(!choices(&explicit).iter().any(|model| model == "claude-opus-5-5"));
        }
    }

    #[test]
    fn a_tier_pinned_by_its_variable_gets_no_ladder_unless_a_probe_wrote_it() {
        let none = Map::new();
        let pinned = ladders_on("vertex", &[("ANTHROPIC_DEFAULT_OPUS_MODEL", "claude-opus-4-7")], &none, &|_| false);
        assert!(pinned.iter().all(|ladder| ladder.tier != "opus"));
        let probed = ladders_on(
            "vertex",
            &[("ANTHROPIC_DEFAULT_OPUS_MODEL", "claude-opus-4-7"), ("CLAUDE_CODE_3P_PROBE_WROTE_OPUS_DEFAULT", "claude-opus-4-7")],
            &none,
            &|_| false,
        );
        let opus = probed.iter().find(|ladder| ladder.tier == "opus").unwrap();
        let get = env(&[("ANTHROPIC_DEFAULT_OPUS_MODEL", "claude-opus-4-7"), ("CLAUDE_CODE_3P_PROBE_WROTE_OPUS_DEFAULT", "claude-opus-4-7")]);
        assert_eq!(head(opus, &get).as_deref(), Some("claude-opus-4-7"));
        assert!(!is_head("claude-opus-5-5", &probed, &get));
    }

    #[test]
    fn an_overridden_older_model_ends_the_ladder() {
        let mut overrides = Map::new();
        overrides.insert("claude-opus-4-7".into(), Value::String("arn:aws:bedrock:custom-opus".into()));
        let ladders = ladders_on("bedrock", &[], &overrides, &|_| false);
        let opus = ladders.iter().find(|ladder| ladder.tier == "opus").unwrap();
        assert_eq!(opus.rungs, ["claude-opus-5-6", "claude-opus-5-5", "claude-opus-5", "claude-opus-4-8", "claude-opus-4-7"]);
    }

    #[test]
    fn rungs_below_a_model_keep_its_window_tag() {
        let none = Map::new();
        let ladders = ladders_on("bedrock", &[], &none, &|_| false);
        let below = rungs_below("claude-opus-5-5[1m]", &ladders);
        assert_eq!(below[0], "claude-opus-5[1m]");
    }

    #[test]
    fn step_downs_keep_rungs_whose_window_holds_up() {
        let below: Vec<String> = ["a", "b", "c"].iter().map(|s| s.to_string()).collect();
        let sizes = |model: &str| match model {
            "p" => 1_000_000,
            "a" => 200_000,
            "b" => 1_000_000,
            _ => 400_000,
        };
        assert_eq!(step_downs_in("p", &below, &sizes, &|_| true), ["b", "c"]);
        assert_eq!(step_downs_in("p", &below, &sizes, &|rung| rung != "b"), ["c"]);
    }

    #[test]
    fn first_party_steps_to_the_next_allowed_model_of_the_family() {
        let wide = |_: &str| 1_000_000;
        assert_eq!(
            first_party_step_down_in("claude-opus-5-5", &|_| false, &|_| true, &wide).as_deref(),
            Some("claude-opus-5")
        );
        assert_eq!(
            first_party_step_down_in("claude-opus-5-5", &|_| false, &|id| id != "claude-opus-5", &wide).as_deref(),
            Some("claude-opus-4-8")
        );
        assert_eq!(first_party_step_down_in("claude-opus-5-5", &|id| id == "claude-opus-5", &|_| true, &wide), None);
        let narrow = |id: &str| if id.starts_with("claude-opus-5-5") { 1_000_000 } else { 200_000 };
        assert_eq!(first_party_step_down_in("claude-opus-5-5", &|_| false, &|_| true, &narrow), None);
    }

    #[test]
    fn a_model_picked_by_name_is_a_user_pick_and_an_alias_or_default_is_not() {
        let none = env(&[]);
        assert!(picked_in("claude-opus-5-5", Some("claude-opus-5-5"), &none));
        assert!(!picked_in("claude-opus-5-5", Some("default"), &none));
        assert!(!picked_in("claude-opus-5-5", Some("opus"), &none));
        assert!(!picked_in("claude-opus-5-5", None, &none));
        let subagent = env(&[("CLAUDE_CODE_SUBAGENT_MODEL", "claude-sonnet-4-5")]);
        assert!(picked_in("claude-sonnet-4-5", None, &subagent));
    }

    #[test]
    fn a_smaller_step_down_only_fits_a_conversation_inside_its_window() {
        let sizes = |model: &str| if model == "wide" { 1_000_000 } else { 200_000 };
        assert!(fits_in("wide", "narrow", 150_000, &sizes));
        assert!(!fits_in("wide", "narrow", 300_000, &sizes));
        assert!(fits_in("narrow", "wide", 900_000, &sizes));
    }

    #[test]
    fn a_rung_that_answers_below_refused_defaults_becomes_its_tiers_default() {
        let ladder = Ladder {
            provider: "bedrock",
            tier: "opus",
            env_var: "ANTHROPIC_DEFAULT_OPUS_MODEL",
            rungs: vec!["claude-opus-5-5".into(), "claude-opus-5".into(), "claude-opus-4-8".into()],
        };
        let unset = env(&[]);
        let refused_head = |rung: &str| rung == "claude-opus-5-5";
        let never = |_: &str, _: &str| false;
        let all = |_: &str| true;
        assert_eq!(tier_move_in(&ladder, 1, "", &unset, &refused_head, &never, &all).as_deref(), Some("claude-opus-5-5"));
        assert_eq!(tier_move_in(&ladder, 0, "", &unset, &refused_head, &never, &all), None);
        assert_eq!(tier_move_in(&ladder, 1, "", &unset, &|_| false, &never, &all), None);
        assert_eq!(tier_move_in(&ladder, 1, "", &unset, &refused_head, &never, &|_| false), None);
        assert_eq!(tier_move_in(&ladder, 2, "", &unset, &refused_head, &never, &all), None);
        let skipped_middle = |rung: &str, _: &str| rung == "claude-opus-5";
        assert_eq!(tier_move_in(&ladder, 2, "", &unset, &refused_head, &skipped_middle, &all).as_deref(), Some("claude-opus-5-5"));
        let skipped_answer = |rung: &str, _: &str| rung == "claude-opus-5";
        assert_eq!(tier_move_in(&ladder, 1, "", &unset, &refused_head, &skipped_answer, &all), None);
        let pinned = env(&[("ANTHROPIC_DEFAULT_OPUS_MODEL", "claude-opus-5-5")]);
        assert_eq!(tier_move_in(&ladder, 1, "", &pinned, &refused_head, &never, &all), None);
        let written = env(&[("ANTHROPIC_DEFAULT_OPUS_MODEL", "claude-opus-5"), ("CLAUDE_CODE_3P_PROBE_WROTE_OPUS_DEFAULT", "claude-opus-5")]);
        let refused_written = |rung: &str| rung == "claude-opus-5";
        assert_eq!(tier_move_in(&ladder, 2, "", &written, &refused_written, &never, &all).as_deref(), Some("claude-opus-5"));
        assert_eq!(tier_move_in(&ladder, 1, "", &written, &refused_written, &never, &all), None);
    }
}
