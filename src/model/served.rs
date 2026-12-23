use crate::model_catalog::published::{self, Catalog};
use serde_json::Value;
use std::sync::Arc;

const FAMILIES: [&str; 3] = ["opus", "sonnet", "haiku"];
const NAMED_FAMILIES: [&str; 4] = ["sonnet", "opus", "haiku", "fable"];
const LEVELS: [&str; 5] = ["low", "medium", "high", "xhigh", "max"];
const STATED: [&str; 8] = [
    "adaptive_thinking",
    "rejects_disabled_thinking",
    "thinking_disabled_effort_cap",
    "context_management",
    "mid_conv_system",
    "mid_conv_tool_change",
    "lean_prompt",
    "refusal_fallback",
];
const REGIONS: [&str; 7] = ["us", "eu", "apac", "jp", "au", "us-gov", "global"];
const WINDOW: (f64, f64) = (1e5, 1e7);
const OUTPUT: (f64, f64) = (1024.0, 128_000.0);
const CAPPED_WINDOW: u64 = 200_000;
const OPT_IN_WINDOW: [&str; 4] = ["claude-sonnet-4-0", "claude-sonnet-4-5", "claude-sonnet-4-6", "claude-opus-4-6"];
const VERSION: &str = crate::config::VERSION;

fn provider() -> &'static str {
    crate::tips::provider()
}

fn catalog_provider() -> &'static str {
    crate::model_catalog::catalog_provider(provider())
}

fn first_party_api() -> bool {
    provider() == "firstParty" && crate::tips::first_party_base_url()
}

fn cloud_platform() -> bool {
    matches!(provider(), "bedrock" | "vertex" | "foundry" | "mantle")
}

fn names_aliases() -> bool {
    !matches!(provider(), "mantle" | "foundry")
}

pub(crate) fn catalog() -> Option<Arc<Catalog>> {
    let active = published::active()?;
    if active.facts_only || published::hosts_own_catalog() {
        return None;
    }
    active.catalog.clone()
}

fn facts_catalog() -> Option<Arc<Catalog>> {
    let active = published::active()?;
    if active.facts_only {
        return published::hosts_own_catalog().then(|| active.catalog.clone()).flatten();
    }
    catalog()
}

fn text<'a>(row: &'a Value, key: &str) -> Option<&'a str> {
    row.get(key).and_then(Value::as_str)
}

fn id_of(row: &Value) -> &str {
    text(row, "id").unwrap_or("")
}

fn undated(id: &str) -> String {
    let key = published::id_key(id);
    match key.rsplit_once('-') {
        Some((head, tail)) if tail.len() == 8 && tail.bytes().all(|byte| byte.is_ascii_digit()) => head.to_string(),
        _ => key,
    }
}

fn row_by_id<'a>(catalog: &'a Catalog, model: &str) -> Option<&'a Value> {
    let wanted = published::id_key(model);
    catalog.rows().iter().find(|row| published::id_key(id_of(row)) == wanted)
}

fn row_by_identity<'a>(catalog: &'a Catalog, model: &str) -> Option<&'a Value> {
    let identity = super::canonical(model);
    if identity != published::id_key(model) {
        if let Some(row) = row_by_id(catalog, &identity) {
            return Some(row);
        }
    }
    catalog.rows().iter().find(|row| published::id_key(id_of(row)) != identity && super::canonical(id_of(row)) == identity)
}

fn row_in<'a>(catalog: &'a Catalog, models: &[&str]) -> Option<&'a Value> {
    let (first, rest) = models.split_first()?;
    if let Some(row) = row_by_id(catalog, first).or_else(|| row_by_identity(catalog, first)) {
        return Some(row);
    }
    rest.iter().find_map(|model| row_by_id(catalog, model))
}

fn resolved(model: &str) -> String {
    let canonical = super::canonical(model);
    if NAMED_FAMILIES.contains(&canonical.as_str()) {
        super::family_default(&canonical)
    } else {
        model.to_string()
    }
}

fn facts_row(catalog: &Catalog, model: &str) -> Option<Value> {
    let model = resolved(model);
    let canonical = super::canonical(&model);
    row_in(catalog, &[&model, &canonical]).cloned()
}

fn runtime(model: &str) -> Option<Value> {
    let catalog = facts_catalog()?;
    facts_row(&catalog, model)?.get("runtime").cloned()
}

fn bounded(value: Option<&Value>, (min, max): (f64, f64)) -> Option<u64> {
    let number = value?.as_f64()?;
    (number.fract() == 0.0 && number >= min && number <= max).then_some(number as u64)
}

fn base_window(model: &str) -> u64 {
    if OPT_IN_WINDOW.contains(&super::canonical(model).as_str()) {
        CAPPED_WINDOW
    } else {
        u64::MAX
    }
}

pub(crate) fn window(model: &str) -> Option<u64> {
    let catalog = facts_catalog()?;
    let row = facts_row(&catalog, model)?;
    let declared = bounded(row.get("runtime").and_then(|runtime| runtime.get("max_input_tokens")).or_else(|| row.get("context_window")), WINDOW)?;
    let held = declared.min(base_window(&resolved(model))).min(base_window(id_of(&row)));
    Some(if crate::env_registry::env_bool("CLAUDE_CODE_DISABLE_1M_CONTEXT") { held.min(CAPPED_WINDOW) } else { held })
}

pub(crate) fn output_ceiling(model: &str) -> Option<u32> {
    bounded(runtime(model)?.get("max_output_tokens"), OUTPUT).map(|tokens| tokens as u32)
}

pub(crate) fn default_output(model: &str) -> Option<u32> {
    bounded(runtime(model)?.get("default_output_tokens"), OUTPUT).map(|tokens| tokens as u32)
}

pub(crate) fn effort_levels(model: &str) -> Option<Vec<String>> {
    let levels = runtime(model)?.get("effort_levels")?.as_array()?.clone();
    Some(levels.iter().filter_map(Value::as_str).map(|level| level.trim().to_lowercase()).collect())
}

pub(crate) fn default_effort(model: &str) -> Option<&'static str> {
    let level = runtime(model)?.get("default_effort")?.as_str()?.trim().to_lowercase();
    LEVELS.iter().copied().find(|known| *known == level)
}

fn listed_capability(model: &str, capability: &str) -> Option<bool> {
    let listed: Vec<String> = runtime(model)?.get("capabilities")?.as_array()?.iter().filter_map(Value::as_str).map(|item| item.trim().to_lowercase()).collect();
    let wanted = capability.trim().to_lowercase();
    if listed.contains(&wanted) {
        Some(true)
    } else {
        listed.contains(&format!("-{wanted}")).then_some(false)
    }
}

pub(crate) fn capability(model: &str, capability: &str) -> Option<bool> {
    let successor = successor_row(model);
    if let Some((row, _)) = successor.as_ref().filter(|_| capability == "fast_mode") {
        // The row offers fast mode in a field of its own, so a missing field is
        // a "no" and not a gap that the predecessor fills in.
        return Some(row.get("fast_mode").is_some_and(Value::is_object));
    }
    match listed_capability(model, capability) {
        Some(false) if successor.is_none() && !described(model) => None,
        other => other,
    }
}

fn known(model: &str) -> bool {
    let canonical = super::canonical(model);
    crate::model_catalog::key_for(&canonical).is_some()
        || crate::model_catalog::by_id(&canonical).is_some()
        || matches!(canonical.as_str(), "claude-3-opus" | "claude-3-sonnet" | "claude-3-haiku")
}

fn compiled_entry(id: &str) -> Option<&'static crate::model_catalog::Entry> {
    let lower = published::id_key(id);
    crate::model_catalog::by_id(&lower).or_else(|| crate::model_catalog::by_provider_id(&lower))
}

fn identity_key(id: &str) -> String {
    match compiled_entry(id) {
        Some(entry) => format!("key:{}", entry.key),
        None => format!("id:{}", published::id_key(id)),
    }
}

fn selectable(row: &Value) -> bool {
    row.get("disabled") != Some(&Value::Bool(true)) && text(row, "section") != Some("deprecated")
}

fn offer_name(catalog: &Catalog) -> &'static str {
    let name = catalog_provider();
    if matches!(name, "anthropic_aws" | "anthropic_google_cloud")
        && !catalog.rows().iter().any(|row| row.get("offered_on").and_then(Value::as_array).is_some_and(|list| list.iter().any(|item| item.as_str() == Some(name))))
    {
        "first_party"
    } else {
        name
    }
}

fn offered(row: &Value, catalog: &Catalog) -> bool {
    match row.get("offered_on").and_then(Value::as_array) {
        None => true,
        Some(list) => {
            let name = offer_name(catalog);
            list.iter().any(|item| item.as_str() == Some(name))
        }
    }
}

fn needs_newer_build(row: &Value) -> bool {
    let Some(min) = text(row, "min_claude_code_version") else { return false };
    let parse = |text: &str| text.split('.').map(|part| part.parse::<u64>().unwrap_or(0)).collect::<Vec<_>>();
    parse(VERSION) < parse(min)
}

fn model_overrides() -> serde_json::Map<String, Value> {
    crate::config::merged_setting("modelOverrides").and_then(|value| value.as_object().cloned()).unwrap_or_default()
}

fn overridden(overrides: &serde_json::Map<String, Value>, id: &str) -> bool {
    overrides.get(id).is_some_and(|value| value.as_str().is_some_and(|text| !text.is_empty()))
}

struct Parsed {
    family: String,
    base: String,
    legacy_version_first: bool,
    clean: bool,
}

pub(super) fn provider_base(id: &str) -> Option<String> {
    let parsed = parse_id(id)?;
    (parsed.clean && crate::model_catalog::by_id(&parsed.base).is_some()).then_some(parsed.base)
}

fn parse_id(id: &str) -> Option<Parsed> {
    let mut text = id.trim().to_lowercase();
    if text.is_empty() || text.chars().any(char::is_whitespace) {
        return None;
    }
    for suffix in ["[1m]", "[2m]"] {
        if let Some(stripped) = text.strip_suffix(suffix) {
            text = stripped.to_string();
        }
    }
    if let Some(at) = text.rfind('/') {
        text = text[at + 1..].to_string();
    }
    if let Some(at) = text.find("anthropic.claude-") {
        let prefix = &text[..at];
        let region = prefix.strip_suffix('.');
        if !(prefix.is_empty() || region.is_some_and(|region| REGIONS.contains(&region))) {
            return None;
        }
        text = text[at + "anthropic.".len()..].to_string();
    }
    let (family, base, legacy) = version_last(&text).or_else(|| version_first(&text))?;
    let trailer = &text[base.len()..];
    if !trailer.is_empty() && !trailer.starts_with(['-', '@']) {
        return None;
    }
    Some(Parsed { family, base, legacy_version_first: legacy, clean: trailer_ok(trailer) })
}

fn short_number(text: &str) -> Option<usize> {
    let run = text.bytes().take_while(u8::is_ascii_digit).count();
    (1..=2).contains(&run).then_some(run)
}

fn version_last(text: &str) -> Option<(String, String, bool)> {
    let rest = text.strip_prefix("claude-")?;
    let letters = rest.bytes().take_while(u8::is_ascii_lowercase).count();
    let family = &rest[..letters];
    let after = rest[letters..].strip_prefix('-').filter(|_| letters > 0)?;
    let major = short_number(after)?;
    let mut used = "claude-".len() + letters + 1 + major;
    if let Some(minor) = after[major..].strip_prefix('-').and_then(short_number) {
        used += 1 + minor;
    }
    Some((family.to_string(), text[..used].to_string(), false))
}

fn version_first(text: &str) -> Option<(String, String, bool)> {
    let rest = text.strip_prefix("claude-")?;
    let major = short_number(rest)?;
    let mut at = major;
    let mut tail = &rest[at..];
    // The minor is taken only when a family still follows it.
    if let Some(minor) = tail.strip_prefix('-').and_then(short_number) {
        let after = &tail[1 + minor..];
        if after.strip_prefix('-').is_some_and(|word| word.starts_with(|c: char| c.is_ascii_lowercase())) {
            at += 1 + minor;
            tail = after;
        }
    }
    let word = tail.strip_prefix('-')?;
    let letters = word.bytes().take_while(u8::is_ascii_lowercase).count();
    if letters == 0 {
        return None;
    }
    let used = "claude-".len() + at + 1 + letters;
    Some((word[..letters].to_string(), text[..used].to_string(), true))
}

fn trailer_ok(trailer: &str) -> bool {
    let mut rest = trailer;
    for suffix in ["-fast", "-latest"] {
        if let Some(stripped) = rest.strip_prefix(suffix) {
            rest = stripped;
            break;
        }
    }
    let digits = |text: &str, min: usize, max: usize| text.len() >= min && text.len() <= max && text.bytes().all(|byte| byte.is_ascii_digit());
    let date_at = |text: &str| text.as_bytes().get(..8).is_some_and(|date| date.iter().all(u8::is_ascii_digit));
    if let Some(stripped) = rest.strip_prefix("-v") {
        if let Some((version, date)) = stripped.split_once('@') {
            if digits(version, 1, 3) && date_at(date) {
                rest = &date[8..];
            }
        }
    } else if let Some(date) = rest.strip_prefix(['-', '@']).filter(|date| date_at(date)) {
        rest = &date[8..];
    }
    if let Some(stripped) = rest.strip_prefix("-v") {
        let (version, tail) = stripped.split_once(':').map_or((stripped, None), |(version, tail)| (version, Some(tail)));
        if digits(version, 1, 3) && tail.is_none_or(|tail| digits(tail, 1, 3)) {
            rest = "";
        }
    }
    rest.is_empty()
}

fn provider_id(row: &Value) -> Option<String> {
    let id = row.get("provider_ids")?.get(catalog_provider())?.as_str()?.trim().to_string();
    let plausible = !id.is_empty()
        && id.len() <= 256
        && id.chars().next().is_some_and(|c| c.is_ascii_alphanumeric())
        && id.chars().all(|c| c.is_ascii_alphanumeric() || "._:@-".contains(c));
    plausible.then_some(id)
}

pub(super) fn bedrock_prefixed(id: &str) -> String {
    let region = crate::runtime_env::var("AWS_REGION").or_else(|_| crate::runtime_env::var("AWS_DEFAULT_REGION")).unwrap_or_else(|_| "us-east-1".into());
    let prefix = if region.starts_with("us-gov-") {
        "us-gov".to_string()
    } else if let Ok(prefix) = crate::runtime_env::var("ANTHROPIC_BEDROCK_REGION_PREFIX") {
        prefix
    } else if region.starts_with("us-") {
        "us".into()
    } else if region.starts_with("eu-") {
        "eu".into()
    } else if region.starts_with("ap-") {
        "apac".into()
    } else {
        "global".into()
    };
    let bare = id.rsplit('/').next().unwrap_or(id);
    match REGIONS.iter().find(|region| bare.starts_with(&format!("{region}.anthropic."))) {
        Some(region) => id.replacen(&format!("{region}."), &format!("{prefix}."), 1),
        None if id.starts_with("anthropic.") => format!("{prefix}.{id}"),
        None => id.to_string(),
    }
}

fn own_provider_id(row: &Value) -> Option<String> {
    let id = provider_id(row)?;
    let id = if provider() == "bedrock" {
        match id.find("anthropic.") {
            Some(at) if REGIONS.iter().any(|region| id[..at].trim_end_matches('.') == *region) || at == 0 => bedrock_prefixed(&id[at..]),
            _ => id,
        }
    } else {
        id
    };
    let collides = known(&id) || compiled_entry(&id).is_some() || id.contains("application-inference-profile/") || super::settings_behaves_as(&id).is_some();
    (!collides).then_some(id)
}

fn session_id(row: &Value, described: Option<bool>) -> Option<String> {
    if matches!(provider(), "firstParty" | "gateway") {
        return Some(id_of(row).to_string());
    }
    let overrides = model_overrides();
    if let Some(entry) = compiled_entry(id_of(row)) {
        return (entry.on(provider()).is_some() || overridden(&overrides, entry.first_party)).then(|| entry.id.to_string());
    }
    if overridden(&overrides, id_of(row)) && described.unwrap_or_else(|| described_row(id_of(row))) {
        return overrides.get(id_of(row)).and_then(Value::as_str).map(str::to_string);
    }
    own_provider_id(row)
}

fn describes(row: &Value) -> bool {
    let Some(runtime) = row.get("runtime") else { return false };
    named_family(row, runtime).is_some()
        && ceilings_fit(runtime)
        && default_output_fits(runtime) == Some(true)
        && efforts_fit(runtime) == Some(true)
        && states_capabilities(runtime)
        && served_here(row, runtime)
}

/// The family of a row that names one plain model of it, such as
/// `claude-opus-5-6`, and that this build may show.
fn named_family(row: &Value, runtime: &Value) -> Option<String> {
    let hidden = row.get("confidential") == Some(&Value::Bool(true)) || row.get("min_claude_code_version") == Some(&Value::Null);
    if hidden || text(row, "name").is_none_or(|name| name.trim().is_empty()) {
        return None;
    }
    let id = id_of(row);
    let parsed = parse_id(id).filter(|parsed| parsed.clean && !parsed.legacy_version_first && parsed.base == id)?;
    let family = text(runtime, "family")?.trim().to_lowercase();
    (NAMED_FAMILIES.contains(&family.as_str()) && family == parsed.family).then_some(family)
}

fn ceilings_fit(runtime: &Value) -> bool {
    bounded(runtime.get("max_input_tokens"), WINDOW).is_some() && bounded(runtime.get("max_output_tokens"), OUTPUT).is_some()
}

/// Whether the default output size is valid, `None` when the row states none.
fn default_output_fits(runtime: &Value) -> Option<bool> {
    let stated = runtime.get("default_output_tokens").filter(|value| !value.is_null())?;
    let limits = bounded(Some(stated), OUTPUT).zip(bounded(runtime.get("max_output_tokens"), OUTPUT));
    Some(limits.is_some_and(|(default, ceiling)| default <= ceiling))
}

/// Whether the effort levels are valid, `None` when the row states none.
fn efforts_fit(runtime: &Value) -> Option<bool> {
    let levels = runtime.get("effort_levels").and_then(Value::as_array)?;
    let levels: Vec<String> = levels.iter().filter_map(Value::as_str).map(|level| level.trim().to_lowercase()).collect();
    let default = text(runtime, "default_effort").map(|level| level.trim().to_lowercase());
    let listed = |level: &str| levels.iter().any(|listed| listed == level);
    Some(match default {
        None => levels.is_empty(),
        Some(level) => listed(&level) && LEVELS.contains(&level.as_str()) && ["low", "medium", "high"].into_iter().all(listed),
    })
}

fn states_capabilities(runtime: &Value) -> bool {
    let capabilities: Vec<String> = runtime.get("capabilities").and_then(Value::as_array).map_or_else(Vec::new, |list| list.iter().filter_map(Value::as_str).map(|cap| cap.trim().to_lowercase()).collect());
    STATED.iter().all(|cap| capabilities.contains(&(*cap).to_string()) != capabilities.contains(&format!("-{cap}")))
}

fn served_here(row: &Value, runtime: &Value) -> bool {
    if provider() == "firstParty" {
        return first_party_id_fits(row);
    }
    let Some(served) = provider_id(row) else { return false };
    if !cloud_platform() || served.contains("-fast") || served.contains("-latest") || !served_id_shape(&served) {
        return false;
    }
    if !parse_id(&served).is_some_and(|parsed| parsed.clean && parsed.base == id_of(row)) {
        return false;
    }
    !matches!(provider(), "bedrock" | "vertex") || runtime.get("eager_input_streaming").and_then(|eager| eager.get(provider())).is_some_and(Value::is_boolean)
}

fn first_party_id_fits(row: &Value) -> bool {
    let first_party = row.get("provider_ids").and_then(|ids| ids.get("first_party")).and_then(Value::as_str).map(str::trim).unwrap_or("");
    first_party.is_empty() || first_party == id_of(row)
}

fn served_id_shape(id: &str) -> bool {
    let claude = |text: &str| {
        text.strip_prefix("claude-").is_some_and(|rest| !rest.is_empty() && rest.split('-').all(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit())))
    };
    match provider() {
        "bedrock" => {
            let rest = REGIONS.iter().find_map(|region| id.strip_prefix(&format!("{region}."))).unwrap_or(id);
            let Some(model) = rest.strip_prefix("anthropic.") else { return false };
            let (model, version) = model.split_once(':').map_or((model, None), |(model, version)| (model, Some(version)));
            claude(model) && version.is_none_or(|version| (1..=3).contains(&version.len()) && version.bytes().all(|byte| byte.is_ascii_digit()))
        }
        "vertex" => {
            let (model, date) = id.split_once('@').map_or((id, None), |(model, date)| (model, Some(date)));
            claude(model) && date.is_none_or(|date| date.len() == 8 && date.bytes().all(|byte| byte.is_ascii_digit()))
        }
        "foundry" => claude(id),
        "mantle" => id.strip_prefix("anthropic.").is_some_and(claude),
        _ => false,
    }
}

fn describable(catalog: &Catalog, row: &Value) -> bool {
    (first_party_api() || cloud_platform()) && offered_as_itself(catalog, row) && describes(row)
}

fn offered_as_itself(catalog: &Catalog, row: &Value) -> bool {
    selectable(row)
        && !row.get("offered_on").is_none_or(Value::is_null)
        && offered(row, catalog)
        && text(row, "behaves_as").is_none_or(|target| target.trim().is_empty())
        && super::settings_behaves_as(id_of(row)).is_none()
}

fn described_in(catalog: &Catalog, row: &Value) -> bool {
    !needs_newer_build(row) && describable(catalog, row)
}

/// The compiled model that a row of the Claude API builds on: the newest one of
/// its family. The row's own values win, and this model fills in what the row
/// leaves out. `None` for a model this build knows and for a row it must not run.
fn predecessor_in(catalog: &Catalog, row: &Value) -> Option<&'static str> {
    if !first_party_api() || known(id_of(row)) || needs_newer_build(row) || !offered_as_itself(catalog, row) {
        return None;
    }
    let runtime = row.get("runtime")?;
    let family = named_family(row, runtime)?;
    (states_nothing_invalid(runtime) && first_party_id_fits(row)).then(|| super::family_alias(&family)).flatten()
}

fn states_nothing_invalid(runtime: &Value) -> bool {
    ceilings_fit(runtime) && default_output_fits(runtime) != Some(false) && efforts_fit(runtime) != Some(false)
}

fn successor_row(model: &str) -> Option<(Value, &'static str)> {
    if known(model) {
        return None;
    }
    let catalog = catalog()?;
    let row = facts_row(&catalog, model)?;
    let predecessor = predecessor_in(&catalog, &row)?;
    Some((row, predecessor))
}

/// The compiled model that `model`, a newer one from the catalog, builds on.
pub(crate) fn predecessor(model: &str) -> Option<&'static str> {
    successor_row(model).map(|(_, predecessor)| predecessor)
}

/// The catalog's name for a model newer than this build.
pub(crate) fn successor_name(model: &str) -> Option<String> {
    let (row, _) = successor_row(model)?;
    text(&row, "name").map(super::access::label).filter(|name| !name.is_empty())
}

pub(crate) fn spelling_key(model: &str) -> String {
    let mut lower = model.to_lowercase();
    for tag in ["[1m]", "[2m]"] {
        lower = lower.replace(tag, "");
    }
    lower.trim().to_string()
}

fn spellings(model: &str) -> Vec<String> {
    let identity = super::canonical(model);
    if spelling_key(&identity) == spelling_key(model) {
        vec![model.to_string()]
    } else {
        vec![model.to_string(), identity]
    }
}

fn mappings(catalog: Option<&Catalog>, picker: Option<&Value>, model: &str) -> Vec<String> {
    let spellings = spellings(model);
    let mut targets = Vec::new();
    if let Some(catalog) = catalog {
        let served = spellings.iter().find_map(|spelling| {
            row_by_id(catalog, spelling).and_then(|row| text(row, "behaves_as")).map(str::trim).filter(|target| !target.is_empty()).map(str::to_string)
        });
        targets.extend(served);
    }
    if let Some(picker) = picker {
        targets.extend(spellings.iter().find_map(|spelling| super::behaves_as_in(picker, spelling)));
    }
    targets
}

const MAPPING_HOPS: usize = 8;

fn mapped_in(catalog: Option<&Catalog>, picker: Option<&Value>, model: &str, seen: &mut Vec<String>, hops: usize) -> Option<String> {
    if hops >= MAPPING_HOPS {
        return None;
    }
    for target in mappings(catalog, picker, model) {
        let key = spelling_key(&target);
        if key.is_empty() || seen.contains(&key) {
            continue;
        }
        if known(&target) {
            return Some(target);
        }
        seen.push(key);
        if let Some(found) = mapped_in(catalog, picker, &target, seen, hops + 1) {
            return Some(found);
        }
    }
    None
}

fn knowledge(catalog: Option<&Catalog>, picker: Option<&Value>, model: &str) -> (&'static str, Option<String>) {
    if known(model) {
        return ("known", None);
    }
    if catalog.is_none() && picker.is_none() {
        return ("unknown", None);
    }
    if let Some(target) = mapped_in(catalog, picker, model, &mut vec![spelling_key(model)], 0) {
        return ("mapped", Some(target));
    }
    let Some(catalog) = catalog else { return ("unknown", None) };
    for spelling in spellings(model) {
        if let Some(row) = row_by_id(catalog, &spelling) {
            return (if described_in(catalog, row) { "described" } else { "unknown" }, None);
        }
    }
    ("unknown", None)
}

fn status(catalog: &Catalog, model: &str) -> &'static str {
    knowledge(Some(catalog), super::behaves_as_picker().as_ref(), model).0
}

pub(crate) fn mapped_target(model: &str) -> Option<String> {
    knowledge(facts_catalog().as_deref(), super::behaves_as_picker().as_ref(), model).1.or_else(|| predecessor(model).map(str::to_string))
}

fn described_row(model: &str) -> bool {
    facts_catalog().is_some_and(|catalog| status(&catalog, model) == "described")
}

pub(crate) fn described(model: &str) -> bool {
    let canonical = super::canonical(model);
    described_row(model) || described_row(&canonical)
}

fn runnable(catalog: &Catalog, row: &Value) -> bool {
    let status = status(catalog, id_of(row));
    if first_party_api() {
        !needs_newer_build(row)
            && (status != "unknown" || row.get("min_claude_code_version").is_some_and(|min| !min.is_null()) || predecessor_in(catalog, row).is_some())
    } else {
        status != "unknown"
    }
}

pub(crate) fn offered_rows(catalog: &Catalog) -> Vec<&Value> {
    catalog.rows().iter().filter(|row| offers(catalog, row)).collect()
}

fn offers(catalog: &Catalog, row: &Value) -> bool {
    selectable(row) && offered(row, catalog) && runnable(catalog, row) && session_id(row, Some(status(catalog, id_of(row)) == "described")).is_some()
}

struct PickerEntry<'a> {
    row: &'a Value,
    selectable: bool,
    family: Option<String>,
    alias_family: Option<&'static str>,
}

fn picker_entries(catalog: &Catalog) -> Vec<PickerEntry<'_>> {
    let aliases: Vec<(String, &'static str)> =
        FAMILIES.iter().filter_map(|family| family_target_in(catalog, family).map(|target| (identity_key(&target), *family))).collect();
    let mut seen = std::collections::HashSet::new();
    catalog
        .rows()
        .iter()
        .filter(|row| {
            let key = spelling_key(id_of(row));
            !key.is_empty() && seen.insert(key)
        })
        .map(|row| {
            let key = identity_key(id_of(row));
            PickerEntry {
                row,
                selectable: offers(catalog, row),
                family: family_of(row),
                alias_family: aliases.iter().rev().find(|(target, _)| *target == key).map(|(_, family)| *family),
            }
        })
        .collect()
}

fn without_1m(value: &str) -> &str {
    let cut = value.len().saturating_sub(4);
    match value.get(cut..) {
        Some(tail) if tail.eq_ignore_ascii_case("[1m]") => &value[..cut],
        _ => value,
    }
}

fn masked(id: &str) -> String {
    let (head, rest) = id.split_once('-').map_or((id, None), |(head, rest)| (head, Some(rest)));
    let shown: String = head.chars().take(3).collect();
    let hidden = "*".repeat(head.chars().count().saturating_sub(3));
    match rest {
        Some(rest) => format!("{shown}{hidden}-{rest}"),
        None => format!("{shown}{hidden}"),
    }
}

const NOT_SUPPORTED: &str = "Not supported in this version of MikMik";

fn unsupported_notice(catalog: &Catalog, row: &Value) -> String {
    let Some(min) = text(row, "min_claude_code_version") else { return NOT_SUPPORTED.into() };
    if !needs_newer_build(row) || !offered(row, catalog) {
        return NOT_SUPPORTED.into();
    }
    if first_party_api() || describable(catalog, row) {
        format!("Requires MikMik v{min} or later")
    } else {
        NOT_SUPPORTED.into()
    }
}

fn alias_runs_on(row: &Value, family: &str) -> bool {
    let target = super::family_default(family);
    let key = spelling_key(id_of(row));
    if !cloud_platform() {
        return spelling_key(&target) == key;
    }
    family == "haiku" && spelling_key(&super::canonical(&target)) == key
}

fn entry_row(catalog: &Catalog, entry: &PickerEntry) -> Option<super::PickerRow> {
    let row = entry.row;
    let id = id_of(row);
    let confidential = row.get("confidential") == Some(&Value::Bool(true));
    let label = text(row, "name")
        .map(super::access::label)
        .filter(|label| !label.is_empty())
        .or_else(|| (provider() != "foundry").then(|| super::display(id)).flatten())
        .or_else(|| Some(super::access::label(&if confidential { masked(without_1m(id)) } else { id.to_string() })).filter(|label| !label.is_empty()))
        .unwrap_or_else(|| "Unknown model".into());
    let description = super::access::server_description(text(row, "description").unwrap_or(""));
    if !entry.selectable {
        if !offered(row, catalog) {
            return None;
        }
        let notice = if !selectable(row) {
            let notice = ["selection_notice", "notice"].iter().find_map(|key| row.get(*key).and_then(|notice| notice.get("text")).and_then(Value::as_str)).unwrap_or("");
            super::access::server_description(notice)
        } else if !runnable(catalog, row) {
            unsupported_notice(catalog, row)
        } else {
            return None;
        };
        let desc = if notice.is_empty() { description } else { notice };
        return Some(super::PickerRow { value: id.to_string(), label, desc: if desc.is_empty() { "Not available".into() } else { desc }, disabled: true, overflow: false });
    }
    let alias = entry.alias_family.or_else(|| (entry.family.as_deref() == Some("fable")).then_some("fable"));
    let value = match alias.filter(|alias| alias_runs_on(row, alias)) {
        Some(alias) => alias.to_string(),
        None => session_id(row, None).unwrap_or_else(|| id.to_string()),
    };
    let desc = if description.is_empty() { super::slogan(entry.family.as_deref().unwrap_or("")).to_string() } else { description };
    if super::access::served_refused(&value) {
        return super::access::served_disabled(&value).map(|reason| super::PickerRow { value, label, desc: reason, disabled: true, overflow: false });
    }
    Some(super::PickerRow { value, label, desc, disabled: false, overflow: false })
}

pub(crate) fn catalog_refusal(catalog: &Catalog, typed: &str, target: &str, keys: [&str; 2]) -> Option<String> {
    let key = |id: &str| super::canonical(without_1m(&id.trim().to_lowercase()).trim());
    let found = row_in(catalog, &[typed, target, keys[0], keys[1]])
        .or_else(|| catalog.rows().iter().find(|row| !selectable(row) && keys.contains(&key(id_of(row)).as_str())));
    let own = row_in(catalog, &[typed]);
    let row = match own {
        Some(own)
            if !found.is_some_and(|found| std::ptr::eq(found, own))
                && (!selectable(own) || first_party_api() && !runnable(catalog, own))
                && found.is_none_or(selectable) =>
        {
            own
        }
        _ => found?,
    };
    if !selectable(row) {
        let notice = ["selection_notice", "notice"].iter().find_map(|field| row.get(*field).and_then(|notice| notice.get("text")).and_then(Value::as_str)).unwrap_or("");
        let notice = super::access::server_description(notice);
        let description = super::access::server_description(text(row, "description").unwrap_or(""));
        return Some(if !notice.is_empty() {
            notice
        } else if !description.is_empty() {
            description
        } else {
            "Not available".into()
        });
    }
    (first_party_api() && !runnable(catalog, row)).then(|| unsupported_notice(catalog, row))
}

pub(crate) fn third_party_picker_rows(rows: Vec<super::PickerRow>) -> Vec<super::PickerRow> {
    match catalog() {
        Some(catalog) if cloud_platform() => third_party_rows_in(&catalog, rows),
        _ => rows,
    }
}

fn third_party_rows_in(catalog: &Catalog, rows: Vec<super::PickerRow>) -> Vec<super::PickerRow> {
    let entries = picker_entries(catalog);
    let overrides = model_overrides();
    let available = |entry: &&'static crate::model_catalog::Entry| entry.on(provider()).is_some() || overridden(&overrides, entry.first_party);
    let pinned: Vec<&str> = NAMED_FAMILIES.iter().copied().filter(|family| super::ladder::picker_pin(family).is_some()).collect();
    let key_of = |value: &str| -> Option<&'static str> {
        let bare = without_1m(value);
        if !NAMED_FAMILIES.contains(&bare) {
            return compiled_entry(bare).filter(available).map(|entry| entry.key);
        }
        if pinned.contains(&bare) {
            return Some("pinned");
        }
        compiled_entry(&super::family_default(bare)).filter(available).map(|entry| entry.key)
    };
    let alias_keys: Vec<&str> = FAMILIES.iter().filter_map(|family| compiled_entry(&super::family_default(family)).filter(available).map(|entry| entry.key)).collect();
    let (mut kept, mut dropped, mut dimmed) = (Vec::new(), Vec::new(), Vec::<(&str, &Value)>::new());
    for entry in &entries {
        let Some(compiled) = compiled_entry(id_of(entry.row)) else { continue };
        if !offered(entry.row, catalog) {
            dropped.push(compiled.key);
        } else if entry.selectable {
            kept.push(compiled.key);
        } else if !selectable(entry.row) && text(entry.row, "section") != Some("deprecated") && !dimmed.iter().any(|(key, _)| *key == compiled.key) {
            dimmed.push((compiled.key, entry.row));
        }
    }
    let mut out = Vec::new();
    for row in rows {
        if row.value.is_empty() {
            out.push(row);
            continue;
        }
        let Some(key) = key_of(&row.value) else { continue };
        if key == "pinned" || kept.contains(&key) {
            out.push(row);
            continue;
        }
        if dropped.contains(&key) {
            continue;
        }
        match dimmed.iter().find(|(dimmed, _)| *dimmed == key) {
            None if alias_keys.contains(&key) => out.push(row),
            Some((_, served)) if without_1m(&row.value) == row.value => {
                let notice = ["selection_notice", "notice"].iter().find_map(|field| served.get(*field).and_then(|notice| notice.get("text")).and_then(Value::as_str)).unwrap_or("");
                let notice = super::access::server_description(notice);
                out.push(super::PickerRow { desc: if notice.is_empty() { "Not available".into() } else { notice }, disabled: true, ..row });
            }
            _ => {}
        }
    }
    for entry in &entries {
        let skip = text(entry.row, "section") == Some("deprecated")
            || !offered(entry.row, catalog)
            || compiled_entry(id_of(entry.row)).is_some()
            || entry.family.as_deref().is_some_and(|family| pinned.contains(&family));
        if !skip {
            out.extend(entry_row(catalog, entry));
        }
    }
    out
}

pub(crate) fn published_picker_rows(rows: &mut Vec<super::PickerRow>) {
    if let Some(catalog) = catalog().filter(|_| first_party_api()) {
        published_rows_in(&catalog, rows);
    }
}

fn published_rows_in(catalog: &Catalog, rows: &mut Vec<super::PickerRow>) {
    let shown: Vec<*const Value> = rows
        .iter()
        .filter(|row| !row.value.is_empty())
        .filter_map(|row| row_in(catalog, &[&super::family_default_or(&row.value)]))
        .map(|row| row as *const Value)
        .collect();
    let fable = super::env_model("fable").is_some() || offered_rows(catalog).iter().any(|row| family_of(row).as_deref() == Some("fable"));
    for entry in picker_entries(catalog) {
        if text(entry.row, "section") == Some("deprecated") || compiled_entry(id_of(entry.row)).is_some() {
            continue;
        }
        if let Some(family) = entry.family.as_deref() {
            if family == "fable" && !fable || rows.iter().any(|row| row.disabled && !row.value.is_empty() && without_1m(&row.value) == family) {
                continue;
            }
        }
        let Some(option) = entry_row(catalog, &entry) else { continue };
        if !shown.contains(&(entry.row as *const Value)) {
            rows.push(option);
            continue;
        }
        if !NAMED_FAMILIES.contains(&option.value.as_str()) {
            continue;
        }
        if let Some(at) = rows.iter().position(|row| without_1m(&row.value) == option.value) {
            let mut name = option.value.clone();
            name[..1].make_ascii_uppercase();
            let slogan = super::slogan(entry.family.as_deref().unwrap_or(""));
            rows[at] = super::PickerRow { desc: format!("{} · {slogan}", option.label), label: name, value: option.value, disabled: false, overflow: false };
        }
    }
}

fn family_of(row: &Value) -> Option<String> {
    if let Some(family) = row.get("runtime").and_then(|runtime| text(runtime, "family")).map(|family| family.trim().to_lowercase()).filter(|family| !family.is_empty()) {
        return Some(family);
    }
    let id = id_of(row).to_lowercase();
    let id = id.strip_suffix("[1m]").unwrap_or(&id);
    if let Some(family) = NAMED_FAMILIES.iter().find(|family| **family == id) {
        return Some((*family).to_string());
    }
    if id == "best" || crate::plan_model::pair(id).is_some() {
        return None;
    }
    NAMED_FAMILIES.iter().find(|family| id.contains(**family)).map(|family| (*family).to_string())
}

fn family_heads<'a>(rows: impl IntoIterator<Item = &'a Value>) -> Vec<(String, String)> {
    let mut heads: Vec<(String, String)> = Vec::new();
    for row in rows {
        if let Some(family) = family_of(row).filter(|family| FAMILIES.contains(&family.as_str())) {
            if !heads.iter().any(|(known, _)| *known == family) {
                heads.push((family, id_of(row).to_string()));
            }
        }
    }
    heads
}

fn head(heads: &[(String, String)], family: &str) -> Option<String> {
    heads.iter().find(|(name, _)| name == family).map(|(_, id)| id.clone())
}

fn alias_targets(catalog: &Catalog, family: &str) -> (Option<String>, Option<String>) {
    let Some(target) = catalog.config.get("provider_alias_targets").and_then(|targets| targets.get(family)).filter(|target| !target.is_null()) else { return (None, None) };
    let trimmed = |value: Option<&Value>| value.and_then(Value::as_str).map(str::trim).filter(|text| !text.is_empty()).map(str::to_string);
    (trimmed(target.get("per_provider").and_then(|per| per.get(catalog_provider()))), trimmed(target.get("default")))
}

fn names_target(catalog: &Catalog, family: &str) -> bool {
    let Some(target) = catalog.config.get("provider_alias_targets").and_then(|targets| targets.get(family)).filter(|target| !target.is_null()) else { return false };
    text(target, "default").is_some_and(|text| !text.trim().is_empty())
        || target.get("per_provider").and_then(Value::as_object).is_some_and(|per| per.values().any(|value| value.as_str().is_some_and(|text| !text.trim().is_empty())))
}

fn offered_targets(catalog: &Catalog, family: &str) -> (Option<String>, Option<String>) {
    let (here, everywhere) = alias_targets(catalog, family);
    if here.is_none() && everywhere.is_none() {
        return (None, None);
    }
    let offered = offered_rows(catalog);
    let resolve = |target: Option<String>| -> Option<String> {
        let target = target?;
        let key = identity_key(&target);
        if catalog.rows().iter().any(|row| identity_key(id_of(row)) == key) {
            return offered.iter().find(|row| identity_key(id_of(row)) == key).map(|row| id_of(row).to_string());
        }
        compiled_entry(&target).filter(|entry| entry.on(provider()).is_some() || matches!(provider(), "firstParty" | "gateway")).map(|entry| entry.id.to_string())
    };
    (resolve(here), resolve(everywhere))
}

fn compiled_default_withheld(catalog: &Catalog, family: &str) -> bool {
    if family == "default" {
        return false;
    }
    let Some(compiled) = crate::model_catalog::alias_default(family, catalog_provider()) else { return false };
    let key = identity_key(compiled);
    let rows: Vec<&Value> = catalog.rows().iter().filter(|row| identity_key(id_of(row)) == key).collect();
    rows.iter().any(|row| !offered(row, catalog))
        || !rows.is_empty() && rows.iter().all(|row| !selectable(row) || status(catalog, id_of(row)) == "unknown" && !first_party_api())
}

fn alias_for(catalog: &Catalog, family: &str, fallback: Option<String>) -> Option<String> {
    if !names_aliases() {
        return None;
    }
    let (here, everywhere) = offered_targets(catalog, family);
    if here.is_some() {
        return here;
    }
    let withheld = compiled_default_withheld(catalog, family);
    if !withheld && crate::model_catalog::alias_overridden_on(family, catalog_provider()) {
        return None;
    }
    if everywhere.is_some() {
        return everywhere;
    }
    if withheld || !names_target(catalog, family) {
        fallback
    } else {
        None
    }
}

fn family_target_in(catalog: &Catalog, family: &str) -> Option<String> {
    if family != "fable" {
        let heads = family_heads(offered_rows(catalog));
        return alias_for(catalog, family, head(&heads, family));
    }
    let target = alias_for(catalog, "fable", None)?;
    let row = row_by_id(catalog, &target);
    if row.is_some() && !first_party_api() && status(catalog, &target) == "described" {
        return None;
    }
    Some(target)
}

fn overrides_keep_compiled(catalog: &Catalog, family: &str, target: &str) -> bool {
    if provider() == "firstParty" {
        return false;
    }
    let overrides = model_overrides();
    let Some(compiled) = crate::model_catalog::alias_default(family, catalog_provider()).and_then(crate::model_catalog::by_id) else { return false };
    if !overridden(&overrides, compiled.first_party) {
        return false;
    }
    let withheld = compiled_default_withheld(catalog, family);
    let row_id = row_by_id(catalog, target).map_or(target, id_of);
    let Some(served) = compiled_entry(target).or_else(|| compiled_entry(row_id)) else {
        return described_row(row_id) && !overridden(&overrides, row_id) && !withheld;
    };
    if !served.key.starts_with(family) || !compiled.key.starts_with(family) {
        return false;
    }
    let order = |key: &str| crate::model_catalog::ENTRIES.iter().position(|entry| entry.key == key);
    order(served.key) < order(compiled.key) && !overridden(&overrides, served.first_party) && !withheld
}

pub(crate) fn family_alias(family: &str) -> Option<String> {
    if !NAMED_FAMILIES.contains(&family) {
        return None;
    }
    let catalog = catalog()?;
    let target = family_target_in(&catalog, family)?;
    if overrides_keep_compiled(&catalog, family, &target) {
        return None;
    }
    if let Some(entry) = compiled_entry(&target) {
        let served = entry.on(provider()).is_some() || overridden(&model_overrides(), entry.first_party) || matches!(provider(), "firstParty" | "gateway");
        return served.then(|| entry.id.to_string());
    }
    let row = row_in(&catalog, &[&target]).cloned().unwrap_or_else(|| serde_json::json!({"id": target}));
    session_id(&row, None)
}

pub(crate) fn seed_stale(catalog: &Catalog) -> Option<(String, String, String)> {
    let ids: Vec<String> = catalog.rows().iter().map(|row| undated(id_of(row))).collect();
    let heads = family_heads(catalog.rows().iter().filter(|row| selectable(row)));
    for family in FAMILIES {
        let (Some(seed), Some(compiled)) = (head(&heads, family), crate::model_catalog::alias_default(family, "first_party")) else { continue };
        if ids.iter().any(|id| id == compiled) {
            continue;
        }
        if crate::model_catalog::by_id(&undated(&seed)).is_none() {
            continue;
        }
        return Some((family.to_string(), compiled.to_string(), seed));
    }
    None
}

fn tagged_1m(id: &str) -> bool {
    id.to_ascii_lowercase().contains("[1m]")
}

pub(crate) fn seed_moves_model(catalog: &Catalog) -> Option<(String, String, Option<String>)> {
    for family in ["opus", "sonnet", "haiku", "fable"] {
        let Some(seed) = family_target_in(catalog, family) else { continue };
        let compiled = crate::model_catalog::alias_default(family, catalog_provider());
        let moved = compiled.is_none_or(|compiled| identity_key(&seed) != identity_key(compiled) || tagged_1m(&seed) != tagged_1m(compiled));
        if moved {
            return Some((format!("the {family} alias"), seed, compiled.map(str::to_string)));
        }
    }
    let (here, everywhere) = if names_aliases() { offered_targets(catalog, "default") } else { (None, None) };
    let state_model = (provider() == "firstParty").then(|| catalog.state.as_ref().and_then(|state| state.get("model")).and_then(Value::as_str).map(str::to_string)).flatten();
    here.or(everywhere).or(state_model).map(|seed| ("the Default".to_string(), seed, None))
}

fn described_model_row(model: &str) -> Option<Value> {
    let bare = model.strip_suffix("[1m]").or_else(|| model.strip_suffix("[1M]")).unwrap_or(model);
    if crate::model_catalog::by_id(bare).is_some() || !described(model) {
        return None;
    }
    let catalog = facts_catalog()?;
    row_in(&catalog, &[bare, bare]).cloned()
}

pub(crate) fn knowledge_cutoff(model: &str) -> Option<String> {
    const MONTHS: [&str; 12] = ["January", "February", "March", "April", "May", "June", "July", "August", "September", "October", "November", "December"];
    let row = described_model_row(model)?;
    let cutoff = row.get("runtime")?.get("knowledge_cutoff")?.as_str()?.trim().to_string();
    let (month, year) = cutoff.split_once(' ')?;
    (MONTHS.contains(&month) && year.len() == 4 && year.bytes().all(|byte| byte.is_ascii_digit())).then_some(cutoff)
}

pub(crate) fn eager_input_streaming(model: &str) -> Option<(Option<bool>, Option<bool>)> {
    if !described(model) {
        return None;
    }
    let eager = runtime(model)?.get("eager_input_streaming")?.clone();
    eager.is_object().then(|| (eager.get("bedrock").and_then(Value::as_bool), eager.get("vertex").and_then(Value::as_bool)))
}

fn switchable(catalog: &Catalog, model: &str) -> bool {
    row_in(catalog, &[model]).is_some_and(|row| {
        (row.get("disabled") != Some(&Value::Bool(true)) || text(row, "section") == Some("deprecated"))
            && session_id(row, None).is_some()
            && (row.get("requires_auto_mode") != Some(&Value::Bool(true)) || crate::model::supports_auto_mode(model))
    })
}

pub(crate) fn refusal_routes(model: &str, compiled: &[(&'static str, &'static str)]) -> Option<Vec<(&'static str, Option<String>)>> {
    let catalog = catalog()?;
    let row = described_model_row(model)?;
    let served = row.get("safeguard_fallback_by_category")?.as_object()?.clone();
    Some(
        compiled
            .iter()
            .map(|(category, target)| {
                let route = served.get(*category).and_then(Value::as_str).and_then(|served| {
                    let id = compiled_entry(served).map_or_else(|| served.to_string(), |entry| entry.id.to_string());
                    (id == *target || switchable(&catalog, served)).then_some(id)
                });
                (*category, route)
            })
            .collect(),
    )
}

fn arn_model(model: &str) -> &str {
    if !model.starts_with("arn:") {
        return model;
    }
    model.rfind('/').map_or(model, |at| &model[at + 1..])
}

pub fn bedrock_profile_prefix(model: &str) -> Option<&'static str> {
    let id = arn_model(model);
    REGIONS.iter().copied().find(|region| id.strip_prefix(region).is_some_and(|rest| rest.starts_with(".anthropic.")))
}

pub fn with_bedrock_profile_prefix(model: &str, prefix: &str) -> String {
    if let Some(current) = bedrock_profile_prefix(model) {
        return model.replacen(&format!("{current}."), &format!("{prefix}."), 1);
    }
    if model.starts_with("anthropic.") {
        return format!("{prefix}.{model}");
    }
    model.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_parse_into_family_and_base() {
        let parsed = parse_id("us.anthropic.claude-opus-4-1-20250805-v1:0").unwrap();
        assert_eq!((parsed.family.as_str(), parsed.base.as_str(), parsed.clean), ("opus", "claude-opus-4-1", true));
        let parsed = parse_id("claude-3-5-sonnet-20241022").unwrap();
        assert!(parsed.legacy_version_first);
        assert_eq!(parsed.base, "claude-3-5-sonnet");
        assert!(!parse_id("claude-opus-5-5-preview").unwrap().clean);
        assert!(parse_id("gpt-5").is_none());
        assert!(trailer_ok("@20250101"));
        assert!(trailer_ok("-v1"));
        assert!(!trailer_ok("-beta"));
    }

    #[test]
    fn a_bedrock_profile_prefix_is_read_and_carried_over() {
        assert_eq!(bedrock_profile_prefix("eu.anthropic.claude-sonnet-4-5-20250929-v1:0"), Some("eu"));
        assert_eq!(bedrock_profile_prefix("us-gov.anthropic.claude-sonnet-4-5-20250929-v1:0"), Some("us-gov"));
        assert_eq!(
            bedrock_profile_prefix("arn:aws:bedrock:eu-west-1:123456789012:inference-profile/global.anthropic.claude-opus-4-8-v1"),
            Some("global")
        );
        assert_eq!(bedrock_profile_prefix("anthropic.claude-haiku-4-5-20251001-v1:0"), None);
        assert_eq!(bedrock_profile_prefix("claude-opus-4-8"), None);
        assert_eq!(bedrock_profile_prefix("arn:aws:bedrock:us-east-1:1:application-inference-profile/abc123"), None);
        assert_eq!(with_bedrock_profile_prefix("us.anthropic.claude-haiku-4-5-20251001-v1:0", "eu"), "eu.anthropic.claude-haiku-4-5-20251001-v1:0");
        assert_eq!(with_bedrock_profile_prefix("anthropic.claude-haiku-4-5-20251001-v1:0", "apac"), "apac.anthropic.claude-haiku-4-5-20251001-v1:0");
        assert_eq!(with_bedrock_profile_prefix("claude-haiku-4-5", "eu"), "claude-haiku-4-5");
    }

    #[test]
    fn rows_answer_by_id_and_by_dated_spelling() {
        let catalog = Catalog {
            surface: "cc".into(),
            config: serde_json::from_value(serde_json::json!({"id": "cc", "models": [
                {"id": "claude-opus-4-1-20250805", "runtime": {"max_input_tokens": 200000}},
                {"id": "claude-opus-5-5", "runtime": {"max_input_tokens": 1000000}}
            ]}))
            .unwrap(),
            state: None,
        };
        assert_eq!(row_in(&catalog, &["claude-opus-5-5[1m]"]).map(id_of), Some("claude-opus-5-5"));
        assert_eq!(row_in(&catalog, &["claude-opus-4-1"]).map(id_of), Some("claude-opus-4-1-20250805"));
        assert_eq!(row_in(&catalog, &["claude-sonnet-5"]).map(id_of), None);
        assert_eq!(bounded(Some(&serde_json::json!(1e6)), WINDOW), Some(1_000_000));
        assert_eq!(bounded(Some(&serde_json::json!(50_000)), WINDOW), None);
        assert_eq!(undated("claude-opus-4-1-20250805"), "claude-opus-4-1");
    }

    fn catalog_of(models: Value) -> Catalog {
        Catalog { surface: "cc".into(), config: serde_json::from_value(serde_json::json!({"id": "cc", "models": models})).unwrap(), state: None }
    }

    fn described_row(id: &str, family: &str, name: &str, min: &str) -> Value {
        serde_json::json!({
            "id": id, "name": name, "description": format!("{name}, from the catalog"), "offered_on": ["first_party"],
            "min_claude_code_version": min,
            "runtime": {
                "family": family, "max_input_tokens": 1_000_000, "max_output_tokens": 128_000, "default_output_tokens": 64_000,
                "effort_levels": ["low", "medium", "high"], "default_effort": "high",
                "capabilities": ["adaptive_thinking", "-rejects_disabled_thinking", "-thinking_disabled_effort_cap", "context_management",
                    "mid_conv_system", "mid_conv_tool_change", "lean_prompt", "-refusal_fallback"]
            }
        })
    }

    #[test]
    fn behaves_as_maps_unknown_models_from_served_rows_then_settings() {
        let picker = serde_json::json!({"options": [
            {"model": "my-gateway-model", "behavesAs": " claude-haiku-4-5 "},
            {"model": "My-Gateway-Model[1m]", "behavesAs": "claude-opus-4-8"},
            {"model": "chain-a", "behavesAs": "chain-b"},
            {"model": "chain-b", "behavesAs": "claude-sonnet-4-6"},
            {"model": "loop-a", "behavesAs": "loop-b"},
            {"model": "loop-b", "behavesAs": "loop-a"},
            {"model": "served-mapped", "behavesAs": "claude-haiku-4-5"}
        ]});
        let mapped = |catalog: Option<&Catalog>, model: &str| knowledge(catalog, Some(&picker), model);
        assert_eq!(mapped(None, "my-gateway-model"), ("mapped", Some("claude-haiku-4-5".to_string())));
        assert_eq!(mapped(None, "MY-GATEWAY-MODEL[1m]"), ("mapped", Some("claude-haiku-4-5".to_string())));
        assert_eq!(mapped(None, "chain-a"), ("mapped", Some("claude-sonnet-4-6".to_string())));
        assert_eq!(mapped(None, "loop-a"), ("unknown", None));
        assert_eq!(mapped(None, "claude-opus-4-8"), ("known", None));
        assert_eq!(knowledge(None, None, "my-gateway-model"), ("unknown", None));
        let catalog = catalog_of(serde_json::json!([
            {"id": "served-mapped", "behaves_as": "claude-opus-4-8"},
            {"id": "my-gateway-model", "behaves_as": "nowhere-model"}
        ]));
        assert_eq!(mapped(Some(&catalog), "served-mapped"), ("mapped", Some("claude-opus-4-8".to_string())));
        assert_eq!(mapped(Some(&catalog), "my-gateway-model"), ("mapped", Some("claude-haiku-4-5".to_string())));
    }

    fn row(value: &str) -> super::super::PickerRow {
        super::super::PickerRow { value: value.into(), label: value.into(), desc: String::new(), disabled: false, overflow: false }
    }

    fn shown(rows: &[super::super::PickerRow]) -> Vec<(String, String, String, bool)> {
        rows.iter().map(|row| (row.value.clone(), row.label.clone(), row.desc.clone(), row.disabled)).collect()
    }

    #[test]
    fn a_published_catalog_adds_rows_for_the_models_only_it_describes() {
        let mut disabled = described_row("claude-sonnet-9", "sonnet", "Sonnet 9", "0.0.1");
        disabled["disabled"] = Value::Bool(true);
        disabled["selection_notice"] = serde_json::json!({"text": "Ask   your <admin>"});
        let mut elsewhere = described_row("claude-opus-10", "opus", "Opus 10", "0.0.1");
        elsewhere["offered_on"] = serde_json::json!(["bedrock"]);
        let catalog = catalog_of(serde_json::json!([
            described_row("claude-opus-9", "opus", "Opus 9", "0.0.1"),
            disabled,
            described_row("claude-haiku-9", "haiku", "Haiku 9", "99.0.0"),
            {"id": "claude-opus-5-5", "name": "Opus 5.5", "offered_on": ["first_party"]},
            elsewhere
        ]));
        let mut rows = vec![row(""), row("opus")];
        published_rows_in(&catalog, &mut rows);
        let text = |value: &str, label: &str, desc: &str, disabled: bool| (value.to_string(), label.to_string(), desc.to_string(), disabled);
        assert_eq!(
            shown(&rows),
            vec![
                text("", "", "", false),
                text("opus", "opus", "", false),
                text("claude-opus-9", "Opus 9", "Opus 9, from the catalog", false),
                text("claude-sonnet-9", "Sonnet 9", "Ask your < admin>", true),
                text("claude-haiku-9", "Haiku 9", "Requires MikMik v99.0.0 or later", true),
            ]
        );
    }

    #[test]
    fn a_published_catalog_filters_the_built_in_rows_and_adds_its_own() {
        let catalog = catalog_of(serde_json::json!([
            {"id": "claude-opus-4-1", "name": "Opus 4.1", "disabled": true, "notice": {"text": "Retired on this platform"}, "offered_on": ["first_party"]},
            {"id": "claude-opus-4-6", "name": "Opus 4.6", "offered_on": ["bedrock"]},
            described_row("claude-opus-9", "opus", "Opus 9", "0.0.1")
        ]));
        let rows = vec![row(""), row("opus"), row("sonnet"), row("claude-opus-4-1"), row("claude-opus-4-6"), row("my-custom-model")];
        let text = |value: &str, label: &str, desc: &str, disabled: bool| (value.to_string(), label.to_string(), desc.to_string(), disabled);
        assert_eq!(
            shown(&third_party_rows_in(&catalog, rows)),
            vec![
                text("", "", "", false),
                text("opus", "opus", "", false),
                text("sonnet", "sonnet", "", false),
                text("claude-opus-4-1", "claude-opus-4-1", "Retired on this platform", true),
                text("claude-opus-9", "Opus 9", "Opus 9, from the catalog", false),
            ]
        );
    }

    #[test]
    fn a_turned_off_catalog_row_refuses_its_model() {
        let catalog = catalog_of(serde_json::json!([
            {"id": "claude-sonnet-9", "disabled": true, "selection_notice": {"text": "Ask   your <admin>"}, "description": "unused"},
            {"id": "claude-opus-9", "section": "deprecated", "description": "Retired"},
            {"id": "claude-opus-10", "disabled": true, "notice": {"text": ""}}
        ]));
        let refusal = |typed: &str| {
            let key = super::super::canonical(without_1m(&typed.to_lowercase()));
            catalog_refusal(&catalog, typed, typed, [&key, &key])
        };
        assert_eq!(refusal("claude-sonnet-9[1m]"), Some("Ask your < admin>".into()));
        assert_eq!(refusal("claude-opus-9"), Some("Retired".into()));
        assert_eq!(refusal("CLAUDE-OPUS-10"), Some("Not available".into()));
        assert_eq!(refusal("claude-haiku-77"), None);
    }
}
