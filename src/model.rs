pub mod access;
pub mod effort;
pub mod ladder;
pub mod gateway_discovery;
pub mod memory;
pub mod provider_warnings;
pub mod unknown;
pub mod served;
mod third_party_picker;
pub mod upgrade;
#[cfg(test)]
pub mod newest_tests;
#[cfg(test)]
mod release_tests;

use crate::model_catalog::LATEST_PER_FAMILY as LATEST;

pub struct ModelInfo {
    pub id: &'static str,
    pub family: &'static str,
    pub display: &'static str,
    pub pricing: &'static str,
    pub context_window: u64,
    pub max_output: u32,
    pub max_output_upper: u32,
    pub default_effort: Option<&'static str>,
    pub capabilities: &'static [&'static str],
}

const LEGACY_REMAP: [&str; 4] = [
    "claude-opus-4-20250514",
    "claude-opus-4-1-20250805",
    "claude-opus-4-0",
    "claude-opus-4-1",
];

const ONE_M_LABEL: [&str; 13] = [
    "claude-haiku-4-5",
    "claude-sonnet-4-0",
    "claude-sonnet-4-5",
    "claude-sonnet-4-6",
    "claude-opus-4-0",
    "claude-opus-4-1",
    "claude-opus-4-5",
    "claude-opus-4-6",
    "claude-opus-4-7",
    "claude-opus-4-8",
    "claude-opus-5",
    "claude-opus-5-5",
    "claude-opus-5-6",
];

const MODEL_ORDER: [&str; 10] = [
    "claude-opus-4-0",
    "claude-sonnet-4-0",
    "claude-opus-4-1",
    "claude-sonnet-4-5",
    "claude-haiku-4-5",
    "claude-opus-4-5",
    "claude-opus-4-6",
    "claude-sonnet-4-6",
    "claude-opus-4-7",
    "claude-opus-4-8",
];

const EFFORT_UNSUPPORTED: [&str; 5] = [
    "claude-opus-4-0",
    "claude-opus-4-1",
    "claude-sonnet-4-0",
    "claude-sonnet-4-5",
    "claude-haiku-4-5",
];

const ADAPTIVE_UNSUPPORTED: [&str; 6] = [
    "claude-opus-4-0",
    "claude-opus-4-1",
    "claude-opus-4-5",
    "claude-sonnet-4-0",
    "claude-sonnet-4-5",
    "claude-haiku-4-5",
];

pub const EFFORT_LEVELS: [&str; 5] = ["low", "medium", "high", "xhigh", "max"];

pub fn canonical(model: &str) -> String {
    let lower = model.to_ascii_lowercase();
    let base = lower.strip_suffix("[1m]").unwrap_or(&lower);
    if base.contains("anthropic.claude-") || base.starts_with("claude-") && base.contains('@') {
        if let Some(id) = served::provider_base(base) {
            return id;
        }
    }
    let base = base.rsplit(['/', ':']).next().unwrap_or(base);
    let base = base
        .strip_prefix("anthropic.")
        .or_else(|| base.strip_prefix("us.anthropic."))
        .or_else(|| base.strip_prefix("eu.anthropic."))
        .unwrap_or(base);
    let base = base.replace(['.', '_'], "-");
    match base.rsplit_once('-') {
        Some((head, tail)) if tail.len() == 8 && tail.chars().all(|c| c.is_ascii_digit()) => {
            head.to_string()
        }
        _ => base,
    }
}

pub fn family_alias(model: &str) -> Option<&'static str> {
    let id = canonical(model);
    LATEST
        .iter()
        .find(|(alias, _)| *alias == id)
        .map(|(_, id)| *id)
}

/// The newest version of a family: on the Claude API the one the published
/// catalog names, else the compiled one of the provider. It ignores
/// `ANTHROPIC_DEFAULT_*_MODEL`.
pub fn newest(family: &str) -> Option<String> {
    let compiled = provider_default(family, crate::tips::provider())?;
    let served = matches!(provider(), Provider::FirstParty).then(|| served::family_alias(family)).flatten();
    Some(served.unwrap_or_else(|| compiled.to_string()))
}

/// The compiled version a family name runs on a provider.
pub fn provider_default(family: &str, provider: &str) -> Option<&'static str> {
    if provider != "bedrock" {
        return crate::model_catalog::alias_default(family, crate::model_catalog::catalog_provider(provider));
    }
    let prefix = crate::api::bedrock_profiles::region_prefix(&crate::api::lane::aws_region());
    crate::model_catalog::bedrock_default(family, &prefix, &crate::api::bedrock_profiles::settled().unwrap_or_default())
}

/// Whether the region of a Bedrock account keeps a family at an older version.
fn held_in_region(family: &str, compiled: &str) -> bool {
    crate::tips::provider() == "bedrock" && crate::model_catalog::alias_default(family, "bedrock") != Some(compiled)
}

pub fn legacy_remap(model: &str) -> Option<String> {
    let raw = model.trim().to_ascii_lowercase();
    let raw = raw.strip_suffix("[1m]").unwrap_or(&raw);
    if !LEGACY_REMAP.contains(&raw) {
        return None;
    }
    let disabled = crate::env_registry::env_bool("CLAUDE_CODE_DISABLE_LEGACY_MODEL_REMAP");
    if disabled {
        return None;
    }
    if !matches!(
        provider(),
        Provider::FirstParty | Provider::AnthropicAws | Provider::AnthropicGoogleCloud
    ) {
        return None;
    }
    Some(family_default("opus"))
}

pub fn small_fast_model() -> String {
    match crate::runtime_env::var("ANTHROPIC_SMALL_FAST_MODEL") {
        Ok(model) if !model.trim().is_empty() => model,
        _ => family_default("haiku"),
    }
}

pub fn family_default(family: &str) -> String {
    let Some(value) = env_model(family) else {
        let compiled = provider_default(family, crate::tips::provider()).unwrap_or(family);
        let served = if held_in_region(family, compiled) { None } else { served::family_alias(family) };
        return served.unwrap_or_else(|| compiled.to_string());
    };
    let base = canonical(&value);
    let native = info_by_id(&base)
        .map(|row| row.context_window >= 1_000_000)
        .unwrap_or(false);
    if native {
        base
    } else {
        value
    }
}

pub fn info(model: &str) -> Option<&'static ModelInfo> {
    let id = family_alias(model).map(str::to_string).unwrap_or_else(|| capability_id(model));
    info_by_id(&id)
}

/// The compiled model whose own rules hold for `model`: itself, or the one that
/// a newer model from the catalog builds on. Compare this id, not `canonical`,
/// where a rule names the newest model of a family.
pub fn rules_id(model: &str) -> String {
    served::predecessor(model).map_or_else(|| canonical(model), str::to_string)
}

pub fn capability_id(model: &str) -> String {
    let id = canonical(model);
    if info_by_id(&id).is_some() {
        return id;
    }
    served::mapped_target(model).map_or(id, |target| canonical(&target))
}

pub fn listed_by_name(model: &str) -> bool {
    info(model).is_some()
}

fn info_by_id(id: &str) -> Option<&'static ModelInfo> {
    MODEL_CATALOG.iter().find(|row| row.id == id)
}

pub fn display(model: &str) -> Option<String> {
    if let Some(name) = served::successor_name(model) {
        return Some(name);
    }
    let id = canonical(model);
    let resolved = family_alias(model).map(str::to_string).unwrap_or_else(|| id.clone());
    let row = info_by_id(&resolved)?;
    let one_m = model.to_ascii_lowercase().contains("[1m]") && ONE_M_LABEL.contains(&id.as_str());
    Some(if one_m {
        format!("{} (1M context)", row.display)
    } else {
        row.display.to_string()
    })
}

pub fn offered_label(model: &str) -> Option<String> {
    if let Some((picker, _)) = model_picker() {
        if let Some(label) = picker.get("options").and_then(serde_json::Value::as_array).and_then(|options| {
            options.iter().find(|option| option.get("model").and_then(serde_json::Value::as_str).map(str::trim) == Some(model))
        }).and_then(|option| option.get("label")?.as_str()).map(str::trim).filter(|label| !label.is_empty()) {
            return Some(label.to_string());
        }
    }
    if crate::model_catalog::by_provider_id(&without_context_tags(model)).is_some() {
        return None;
    }
    offered_label_in(model, &gateway_discovery::rows(), access::option_labels)
}

fn without_context_tags(model: &str) -> String {
    let mut out = model.to_string();
    for tag in ["[1m]", "[2m]", "[1M]", "[2M]"] {
        out = out.replace(tag, "");
    }
    out
}

fn offered_label_in(model: &str, gateway: &[PickerRow], options: impl FnOnce() -> Vec<(String, String)>) -> Option<String> {
    let bare = without_context_tags(model);
    if let Some(row) = gateway.iter().find(|row| without_context_tags(&row.value) == bare) {
        if row.label.is_empty() {
            return None;
        }
        if row.label == access::label(&row.value) {
            return Some(display(&row.value).unwrap_or_else(|| row.label.clone()));
        }
        return Some(row.label.clone());
    }
    options().into_iter().find(|(value, _)| without_context_tags(value) == bare).map(|(_, label)| label).filter(|label| !label.is_empty())
}

pub struct PickerRow {
    pub value: String,
    pub label: String,
    pub desc: String,
    pub disabled: bool,
    pub overflow: bool,
}

pub fn slogan(family: &str) -> &'static str {
    match family {
        "opus" => "For complex work and everyday tasks",
        "sonnet" => "Most efficient for simpler tasks",
        "haiku" => "Fastest for quick answers",
        "fable" => "For your toughest challenges",
        _ => "",
    }
}

pub fn family_label(family: &str) -> &'static str {
    match family {
        "opus" => "Opus",
        "sonnet" => "Sonnet",
        "haiku" => "Haiku",
        "fable" => "Fable",
        _ => "",
    }
}

pub fn env_model(family: &str) -> Option<String> {
    let key = format!("ANTHROPIC_DEFAULT_{}_MODEL", family.to_ascii_uppercase());
    crate::runtime_env::var(key)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

pub fn price_suffix(model: &str) -> String {
    if matches!(provider(), Provider::Bedrock | Provider::Vertex | Provider::Foundry) {
        return String::new();
    }
    let Some(row) = info(model) else {
        return String::new();
    };
    let price = match row.pricing {
        "tier_2_10" | "tier_2_10_cache_read_0_10" => "$2/$10 per Mtok",
        "tier_3_15" => "$3/$15 per Mtok",
        "tier_5_25" => "$5/$25 per Mtok",
        "tier_15_75" => "$15/$75 per Mtok",
        "tier_10_50" | "tier_10_50_cache_read_0_25" => "$10/$50 per Mtok",
        "tier_4_20_cache_read_0_20" => "$4/$20 per Mtok",
        "tier_8_40_cache_read_0_20" => "$8/$40 per Mtok",
        "haiku_35" => "$0.80/$4 per Mtok",
        "haiku_45" => "$1/$5 per Mtok",
        "haiku_55" => "$0.10/$0.50 per Mtok ($0.50/$2.50 for prompts over 100k)",
        _ => return String::new(),
    };
    format!(" · {price}")
}

fn latest_info(family: &str) -> Option<&'static ModelInfo> {
    LATEST
        .iter()
        .find(|(alias, _)| *alias == family)
        .and_then(|(_, id)| info_by_id(id))
}

fn identity(value: &str) -> String {
    let id = canonical(value);
    match LATEST.iter().find(|(alias, _)| *alias == id) {
        Some((alias, _)) => canonical(&family_default(alias)),
        None => id,
    }
}

pub fn same_model(a: &str, b: &str) -> bool {
    identity(a) == identity(b)
}

pub fn picker_model(value: &str) -> String {
    identity(value)
}

fn model_family(value: &str) -> Option<&'static str> {
    ["opus", "sonnet", "haiku", "fable"]
        .into_iter()
        .find(|family| value.contains(family))
}

fn family_picker_row(family: &str) -> PickerRow {
    if let Some(raw) = env_model(family) {
        let upper = family.to_ascii_uppercase();
        let name = crate::env_registry::env_str(&format!("ANTHROPIC_DEFAULT_{upper}_MODEL_NAME"));
        let described = crate::env_registry::env_str(&format!("ANTHROPIC_DEFAULT_{upper}_MODEL_DESCRIPTION"));
        let derived = if name.is_none() { display(&raw) } else { None };
        let one_m = matches!(family, "opus" | "sonnet")
            && !crate::env_registry::env_bool("CLAUDE_CODE_DISABLE_1M_CONTEXT")
            && raw.to_ascii_lowercase().contains("[1m]");
        let desc = described.unwrap_or_else(|| match derived {
            Some(_) => format!("Custom {} model ({raw})", family_label(family)),
            None => format!("Custom {} model{}", family_label(family), if one_m { " (1M context)" } else { "" }),
        });
        let label = name.or(derived).unwrap_or_else(|| raw.clone());
        return PickerRow {
            value: family.to_string(),
            label,
            desc,
            disabled: false,
            overflow: false,
        };
    }
    let desc = match latest_info(family) {
        Some(row) => format!("{} · {}{}", row.display, slogan(family), price_suffix(row.id)),
        None => String::new(),
    };
    PickerRow {
        value: family.to_string(),
        label: family_label(family).to_string(),
        desc,
        disabled: false,
        overflow: false,
    }
}

fn tail_picker_row(model: &str) -> PickerRow {
    let alias = LATEST.iter().any(|(family, _)| *family == model);
    let Some(label) = (!alias).then(|| display(model)).flatten() else {
        return PickerRow {
            value: model.to_string(),
            label: model.to_string(),
            desc: "Custom model".to_string(),
            disabled: false,
            overflow: false,
        };
    };
    let id = canonical(model);
    let Some(family) = model_family(&id) else {
        return PickerRow {
            value: model.to_string(),
            label,
            desc: format!("Custom model ({model})"),
            disabled: false,
            overflow: false,
        };
    };
    let latest = latest_info(family);
    let older = latest.is_some_and(|row| {
        match (
            MODEL_CATALOG.iter().position(|entry| entry.id == id),
            MODEL_CATALOG.iter().position(|entry| entry.id == row.id),
        ) {
            (Some(at), Some(latest_at)) => at < latest_at,
            _ => id != row.id,
        }
    });
    let desc = match (older, latest) {
        (true, Some(row)) => format!(
            "Newer version available · select {} for {}",
            family_label(family),
            row.display
        ),
        _ => format!("{} ({model})", slogan(family)),
    };
    PickerRow {
        value: model.to_string(),
        label,
        desc,
        disabled: false,
        overflow: false,
    }
}

pub fn picker_rows(default_display: &str, default_model: &str, current: Option<&str>) -> Vec<PickerRow> {
    let default_display = if default_display.is_empty() { "Default" } else { default_display };
    let (setting, source) = access::default_setting(crate::agent::tier_default_model());
    let tail = if source == access::DefaultSource::Tier {
        if default_display == "Default" { price_suffix(&identity(default_model)) } else { price_suffix(default_model) }
    } else {
        let source = if source != access::DefaultSource::Env && access::tier_restricted(&crate::agent::tier_default_model()) {
            access::DefaultSource::Enforced
        } else {
            source
        };
        access::source_suffix(source).to_string()
    };
    let provider = crate::tips::provider();
    let cloud = matches!(provider, "bedrock" | "vertex" | "foundry" | "mantle");
    let mut rows = vec![PickerRow {
        value: String::new(),
        // `!Wm()`: Bedrock, Vertex, Foundry and Mantle recommend nothing.
        label: if cloud { "Default" } else { "Default (recommended)" }.to_string(),
        desc: format!("Use the default model (currently {default_display}){tail}"),
        disabled: false,
        overflow: false,
    }];
    let restricted = access::restricted();
    if cloud {
        let overrides = crate::config::merged_setting("modelOverrides").and_then(|value| value.as_object().cloned()).unwrap_or_default();
        let serves = |key: &str| {
            crate::model_catalog::by_key(key).is_some_and(|entry| {
                entry.on(provider).is_some() || overrides.get(entry.first_party).and_then(serde_json::Value::as_str).is_some_and(|target| !target.is_empty())
            })
        };
        let haiku_alias = canonical(&family_default("haiku"));
        let region = (provider == "bedrock").then(crate::api::lane::aws_region);
        let lineup = third_party_picker::Lineup {
            provider,
            serves: &serves,
            pinned: &ladder::picker_pin,
            custom: &family_picker_row,
            haiku_alias: &haiku_alias,
            region: region.as_deref(),
            one_m: access::one_m_enabled(),
        };
        rows.extend(lineup.rows());
        let fable_served = latest_info("fable").and_then(|row| crate::model_catalog::by_id(row.id)).is_some_and(|entry| serves(entry.key));
        if env_model("fable").is_some() || fable_served {
            place_fable(&mut rows, family_picker_row("fable"), default_model, restricted);
        }
    } else {
        if env_model("opus").is_some() {
            rows.push(family_picker_row("opus"));
        }
        rows.push(family_picker_row("sonnet"));
        rows.push(family_picker_row("haiku"));
        let leading = rows[1].value.clone();
        let mut together: Vec<&str> = model_family(default_model).into_iter().collect();
        if env_model(&leading).is_some() || restricted && !access::allowed(&leading) {
            together.extend(model_family(&leading));
        }
        let at = 1 + rows[1..]
            .iter()
            .take_while(|row| model_family(&row.value).is_some_and(|family| together.contains(&family)))
            .count();
        rows.insert(at, family_picker_row("fable"));
        if !rows.iter().any(|row| row.value == "opus") {
            rows.insert(1, family_picker_row("opus"));
        }
    }
    let mut rows = served::third_party_picker_rows(rows);
    if matches!(provider, "bedrock" | "vertex") {
        for row in &mut rows {
            let bare = row.value.trim_end_matches("[1m]");
            let Some(entry) = crate::model_catalog::by_id(bare) else { continue };
            let Some(id) = entry.on(provider) else { continue };
            let mut value = if provider == "bedrock" { served::bedrock_prefixed(id) } else { id.to_string() };
            if bare.len() != row.value.len() {
                value.push_str("[1m]");
            }
            row.value = value;
        }
    }
    if let Some(custom) = crate::env_registry::env_str("ANTHROPIC_CUSTOM_MODEL_OPTION") {
        if !rows.iter().any(|row| row.value == custom) {
            let label = crate::env_registry::env_str("ANTHROPIC_CUSTOM_MODEL_OPTION_NAME")
                .or_else(|| display(&custom))
                .unwrap_or_else(|| custom.clone());
            let desc = crate::env_registry::env_str("ANTHROPIC_CUSTOM_MODEL_OPTION_DESCRIPTION")
                .unwrap_or_else(|| format!("Custom model ({custom})"));
            rows.push(PickerRow { value: custom, label, desc, disabled: false, overflow: false });
        }
    }
    for row in gateway_discovery::rows().into_iter().map(gateway_discovery::named) {
        let wanted = identity(&row.value);
        if !rows.iter().any(|existing| existing.value == row.value || !existing.value.is_empty() && identity(&existing.value) == wanted) {
            rows.push(row);
        }
    }
    for offered in access::offered_rows() {
        let wanted = identity(&offered.value);
        let one_m = offered.value.to_ascii_lowercase().ends_with("[1m]");
        let covered = rows.iter().any(|row| {
            row.value == offered.value
                || !row.value.is_empty() && identity(&row.value) == wanted && row.value.to_ascii_lowercase().ends_with("[1m]") == one_m
        });
        if !covered {
            rows.push(PickerRow { value: offered.value, label: offered.label, desc: offered.description, disabled: offered.disabled, overflow: false });
        }
    }
    served::published_picker_rows(&mut rows);
    let mut rows = curated_rows(rows);
    if let Some(current) = current {
        // A session on `opus` sees the row of the model it runs as `opus`.
        if cloud && current == "opus" && !rows.iter().any(|row| row.value == "opus") {
            let runs = canonical(&family_default("opus"));
            for row in rows.iter_mut().filter(|row| !row.value.ends_with("[1m]") && canonical(&row.value) == runs) {
                row.value = "opus".into();
            }
        }
        let wanted = identity(current);
        let covered = rows
            .iter()
            .any(|row| !row.value.is_empty() && identity(&row.value) == wanted);
        if !covered {
            rows.push(tail_picker_row(current));
        }
    }
    let mut rows = restrict_rows(rows, restricted);
    // The row that runs the organization's default says so.
    if source == access::DefaultSource::Org {
        let (wanted, one_m) = (identity(&setting), setting.to_ascii_lowercase().ends_with("[1m]"));
        for row in rows.iter_mut().filter(|row| !row.value.is_empty() && row.value != "haiku" && crate::plan_model::pair(&row.value).is_none()) {
            let model = family_default_or(&row.value);
            if identity(&model) == wanted && model.to_ascii_lowercase().ends_with("[1m]") == one_m {
                row.desc.push_str(access::source_suffix(source));
            }
        }
    }
    for row in rows.iter_mut().filter(|row| !row.disabled && !row.value.is_empty()) {
        let model = family_default_or(&row.value);
        if let Some(suffix) = crate::fable_consent::dimmed_picker_row(&model) {
            row.disabled = true;
            row.label = "Fable (disabled)".into();
            row.desc.push_str(suffix);
        }
    }
    let (enabled, disabled): (Vec<_>, Vec<_>) = rows.into_iter().partition(|row| !row.disabled);
    enabled.into_iter().chain(disabled).collect()
}

/// Fable goes after Default and past the rows of the family that leads the
/// list: the family a pinned alias row names, or else the default model's.
fn place_fable(rows: &mut Vec<PickerRow>, fable: PickerRow, default_model: &str, restricted: bool) {
    let leading = rows.get(1).map(|row| row.value.as_str()).unwrap_or_default();
    let alias = LATEST.iter().any(|(family, _)| *family == leading.to_ascii_lowercase().trim_end_matches("[1m]"));
    let mut families: Vec<&str> = Vec::new();
    if alias {
        families.extend(model_family(leading));
        if restricted && !access::allowed(leading) {
            families.extend(model_family(default_model));
        }
    } else {
        families.extend(model_family(default_model));
    }
    let at = 1 + rows[1..].iter().take_while(|row| model_family(&row.value).is_some_and(|family| families.contains(&family))).count();
    rows.insert(at, fable);
}

fn model_picker() -> Option<(serde_json::Value, bool)> {
    let sources = crate::config::setting_by_source("modelPicker");
    ["policySettings", "flagSettings", "userSettings"]
        .into_iter()
        .find_map(|wanted| sources.iter().find(|(name, _)| name == wanted).map(|(name, value)| (value.clone(), name == "policySettings")))
}

pub fn settings_behaves_as(model: &str) -> Option<String> {
    behaves_as_picker().and_then(|picker| behaves_as_in(&picker, model))
}

pub fn behaves_as_in(picker: &serde_json::Value, model: &str) -> Option<String> {
    let key = served::spelling_key(model);
    if key.is_empty() {
        return None;
    }
    let option = picker
        .get("options")?
        .as_array()?
        .iter()
        .find(|option| option.get("model").and_then(serde_json::Value::as_str).is_some_and(|named| served::spelling_key(named) == key))?;
    option.get("behavesAs").and_then(serde_json::Value::as_str).map(str::trim).filter(|target| !target.is_empty()).map(str::to_string)
}

pub fn behaves_as_picker() -> Option<serde_json::Value> {
    let (picker, _) = model_picker()?;
    let declared = picker.get("options").and_then(serde_json::Value::as_array).is_some_and(|options| {
        options.iter().any(|option| option.get("behavesAs").and_then(serde_json::Value::as_str).is_some_and(|target| !target.trim().is_empty()))
    });
    declared.then_some(picker)
}

fn curated_rows(rows: Vec<PickerRow>) -> Vec<PickerRow> {
    let Some((picker, managed)) = model_picker() else { return rows };
    curated_rows_in(rows, &picker, managed)
}

fn curated_rows_in(rows: Vec<PickerRow>, picker: &serde_json::Value, managed: bool) -> Vec<PickerRow> {
    let mut seen = std::collections::HashSet::new();
    let mut curated = Vec::new();
    for option in picker.get("options").and_then(serde_json::Value::as_array).into_iter().flatten() {
        let text = |key: &str| option.get(key).and_then(serde_json::Value::as_str).map(str::trim).filter(|text| !text.is_empty()).map(str::to_string);
        let Some(model) = text("model") else { continue };
        if !seen.insert(model.clone()) || deprecation(&model).is_some_and(|dep| dep.remapped_to.is_some() || dep.past) || !access::allowed(&model) {
            continue;
        }
        let label = text("label").or_else(|| display(&model)).unwrap_or_else(|| model.clone());
        let desc = text("description").unwrap_or_else(|| {
            if managed { format!("Managed by your organization ({model})") } else { format!("Custom model ({model})") }
        });
        match access::served_disabled(&model) {
            Some(reason) => curated.push(PickerRow { value: model, label, desc: reason, disabled: true, overflow: false }),
            None => curated.push(PickerRow { value: model, label, desc, disabled: false, overflow: false }),
        }
    }
    if curated.is_empty() {
        return rows;
    }
    if picker.get("replaceBuiltInOptions").and_then(serde_json::Value::as_bool) == Some(true) {
        return rows.into_iter().filter(|row| row.value.is_empty()).chain(curated).collect();
    }
    let mut rows = rows;
    if matches!(provider(), Provider::Bedrock | Provider::Vertex | Provider::Foundry) {
        for row in curated {
            if !rows.iter().any(|existing| existing.value == row.value) {
                rows.push(row);
            }
        }
        return rows;
    }
    for row in curated {
        // A plan-mode alias is a distinct choice even when its chat model is Sonnet.
        let (wanted, one_m) = (identity(&row.value), row.value.to_ascii_lowercase().ends_with("[1m]"));
        let offered = rows.iter().any(|existing| {
            existing.value == row.value
                || !existing.value.is_empty()
                    && identity(&existing.value) == wanted
                    && existing.value.to_ascii_lowercase().ends_with("[1m]") == one_m
        });
        if !offered {
            rows.push(row);
        }
    }
    rows
}

fn family_default_or(value: &str) -> String {
    match LATEST.iter().find(|(alias, _)| *alias == value.to_ascii_lowercase().trim_end_matches("[1m]")) {
        Some((alias, _)) => family_default(alias),
        None => crate::requested_model_id(value),
    }
}

fn restrict_rows(rows: Vec<PickerRow>, restricted: bool) -> Vec<PickerRow> {
    if !restricted {
        return rows;
    }
    let allowed: Vec<bool> = rows.iter().map(|row| row.value.is_empty() || access::allowed(&row.value)).collect();
    let mut stepped = std::collections::HashSet::new();
    let mut kept = Vec::new();
    for (at, row) in rows.iter().enumerate() {
        if allowed[at] {
            kept.push(PickerRow { value: row.value.clone(), label: row.label.clone(), desc: row.desc.clone(), disabled: row.disabled, overflow: row.overflow });
            continue;
        }
        let lowered = row.value.to_ascii_lowercase();
        let family = lowered.strip_suffix("[1m]").unwrap_or(&lowered);
        if !LATEST.iter().any(|(alias, _)| *alias == family) || !access::serves_catalog() {
            continue;
        }
        let Some(newest) = access::newest_allowed(family) else { continue };
        let wide = family != lowered && (family != "opus" && family != "sonnet" || access::one_m_enabled()) && access::takes_1m_suffix(&newest);
        let pick = if wide { format!("{newest}[1m]") } else { newest.clone() };
        let offered = rows.iter().enumerate().any(|(other, row)| {
            other != at
                && !row.value.is_empty()
                && row.value.to_ascii_lowercase().ends_with("[1m]") == wide
                && identity(&row.value) == canonical(&newest)
                && allowed[other]
        });
        if offered || !stepped.insert(pick.clone()) {
            continue;
        }
        kept.push(tail_picker_row(&pick));
    }
    kept
}

fn anthropic_hosted() -> bool {
    !matches!(provider(), Provider::Bedrock | Provider::Vertex | Provider::Foundry | Provider::Mantle)
}

fn same_pinned_id(a: &str, b: &str) -> bool {
    let strip = |id: &str| {
        let lower = id.to_ascii_lowercase();
        lower.strip_suffix("[1m]").map(str::to_string).unwrap_or(lower)
    };
    strip(a) == strip(b)
}

pub fn pinned_capability(model: &str, capability: &str) -> Option<bool> {
    if anthropic_hosted() {
        return None;
    }
    const PINS: [(&str, &str); 5] = [
        ("ANTHROPIC_DEFAULT_FABLE_MODEL", "ANTHROPIC_DEFAULT_FABLE_MODEL_SUPPORTED_CAPABILITIES"),
        ("ANTHROPIC_DEFAULT_OPUS_MODEL", "ANTHROPIC_DEFAULT_OPUS_MODEL_SUPPORTED_CAPABILITIES"),
        ("ANTHROPIC_DEFAULT_SONNET_MODEL", "ANTHROPIC_DEFAULT_SONNET_MODEL_SUPPORTED_CAPABILITIES"),
        ("ANTHROPIC_DEFAULT_HAIKU_MODEL", "ANTHROPIC_DEFAULT_HAIKU_MODEL_SUPPORTED_CAPABILITIES"),
        ("ANTHROPIC_CUSTOM_MODEL_OPTION", "ANTHROPIC_CUSTOM_MODEL_OPTION_SUPPORTED_CAPABILITIES"),
    ];
    for (model_var, capabilities_var) in PINS {
        let Some(pinned) = crate::env_registry::env_str(model_var) else { continue };
        let Ok(list) = crate::runtime_env::var(capabilities_var) else { continue };
        if !same_pinned_id(model, &pinned) {
            continue;
        }
        return Some(list.to_lowercase().split(',').any(|entry| entry.trim() == capability));
    }
    None
}

pub fn env_capability(model: &str, capability: &str) -> Option<bool> {
    let table = crate::env_registry::env_str("CLAUDE_CODE_MODEL_CAPABILITIES")?;
    let id = {
        let mut out = String::new();
        let mut rest = model;
        while let Some(at) = rest.to_ascii_lowercase().find("[1m]") {
            out.push_str(&rest[..at]);
            rest = &rest[at + 4..];
        }
        out.push_str(rest);
        out
    };
    let mut found = None;
    for entry in table.split(';') {
        let list = match entry.find('=') {
            Some(at) => {
                let target = entry[..at].trim();
                if target.is_empty() {
                    continue;
                }
                let applies = match target.strip_suffix('*') {
                    Some(prefix) => id.starts_with(prefix),
                    None => id == target,
                };
                if !applies {
                    continue;
                }
                &entry[at + 1..]
            }
            None => entry,
        };
        for item in list.split(',') {
            let item = item.trim();
            let (name, on) = match item.strip_prefix('-') {
                Some(name) => (name, false),
                None => (item, true),
            };
            if name == capability {
                found = Some(on);
            }
        }
    }
    found
}

pub fn has_capability(model: &str, capability: &str) -> Option<bool> {
    if let Some(listed) = env_capability(model, capability) {
        return Some(listed);
    }
    if let Some(served) = served::capability(model, capability) {
        return Some(served);
    }
    info(model).map(|row| row.capabilities.contains(&capability))
}

pub fn eager_input_streaming(model: &str) -> (bool, bool) {
    match info(model).map(|row| row.id) {
        Some("claude-3-5-haiku" | "claude-sonnet-4-0" | "claude-sonnet-4-5" | "claude-opus-4-5" | "claude-opus-4-6") => (false, true),
        Some(
            "claude-sonnet-4-6" | "claude-sonnet-5" | "claude-sonnet-5-5" | "claude-sonnet-5-6" | "claude-opus-4-7" | "claude-opus-4-8" | "claude-opus-5"
            | "claude-opus-5-5" | "claude-opus-5-6" | "claude-fable-5" | "claude-fable-5-1" | "claude-fable-5-2",
        ) => (true, true),
        _ => match served::eager_input_streaming(model) {
            Some((bedrock, vertex)) => (bedrock == Some(true), vertex == Some(true)),
            None => (false, false),
        },
    }
}

pub fn accepts_temperature(model: &str) -> bool {
    if crate::api::temperature_refused(model) {
        return false;
    }
    pinned_capability(model, "temperature").unwrap_or_else(|| {
        let id = capability_id(model);
        id.contains("claude-3-") || MODEL_ORDER.iter().take_while(|m| **m != "claude-opus-4-7").any(|m| *m == id)
    })
}

pub fn supports_thinking(model: &str) -> bool {
    if let Some(pinned) = pinned_capability(model, "thinking") {
        return pinned;
    }
    !capability_id(model).contains("claude-3-")
}

pub fn rejects_disabled_thinking(model: &str) -> bool {
    if crate::api::disabled_thinking_refused(model) {
        return true;
    }
    const ACCEPTS_DISABLED: [&str; 12] = [
        "claude-opus-4-0",
        "claude-opus-4-1",
        "claude-opus-4-5",
        "claude-opus-4-6",
        "claude-opus-4-7",
        "claude-opus-4-8",
        "claude-opus-5",
        "claude-sonnet-4-0",
        "claude-sonnet-4-5",
        "claude-sonnet-4-6",
        "claude-sonnet-5",
        "claude-haiku-4-5",
    ];
    let id = model.trim_end_matches("[1m]");
    if id.starts_with("claude-") && ACCEPTS_DISABLED.contains(&id) {
        return false;
    }
    if let Some(listed) = env_capability(id, "rejects_disabled_thinking") {
        return listed && thinking_off_gate(id);
    }
    if id.starts_with("claude-") && !ACCEPTS_DISABLED.contains(&id) {
        return true;
    }
    false
}

fn thinking_off_gate(id: &str) -> bool {
    !(id.contains("claude-3-") || id.starts_with("claude-") && {
        const ACCEPTS_DISABLED: [&str; 12] = [
            "claude-opus-4-0",
            "claude-opus-4-1",
            "claude-opus-4-5",
            "claude-opus-4-6",
            "claude-opus-4-7",
            "claude-opus-4-8",
            "claude-opus-5",
            "claude-sonnet-4-0",
            "claude-sonnet-4-5",
            "claude-sonnet-4-6",
            "claude-sonnet-5",
            "claude-haiku-4-5",
        ];
        ACCEPTS_DISABLED.contains(&id)
    })
}

pub fn adaptive_thinking(model: &str) -> bool {
    if let Some(pinned) = pinned_capability(model, "adaptive_thinking") {
        return pinned;
    }
    let id = capability_id(model);
    if budgeted_by_env(&id, crate::env_registry::env_bool("CLAUDE_CODE_DISABLE_ADAPTIVE_THINKING")) {
        return false;
    }
    if id.contains("claude-3-") || ADAPTIVE_UNSUPPORTED.contains(&id.as_str()) {
        return false;
    }
    if let Some(listed) = env_capability(&id, "adaptive_thinking") {
        return listed;
    }
    if id == "claude-mythos-5" {
        return true;
    }
    has_capability(&id, "adaptive_thinking").unwrap_or(true)
}

pub fn supports_effort(model: &str) -> bool {
    if let Some(pinned) = pinned_capability(model, "effort") {
        return pinned;
    }
    let id = capability_id(model);
    if let Some(listed) = env_capability(&id, "effort") {
        return listed;
    }
    if let Some(levels) = served::effort_levels(model) {
        return !levels.is_empty();
    }
    effort_by_default(&id, crate::env_registry::env_bool("CLAUDE_CODE_ALWAYS_ENABLE_EFFORT"), effort_lane(model))
}

fn budgeted_by_env(id: &str, disable_adaptive: bool) -> bool {
    disable_adaptive && (id.contains("opus-4-6") || id.contains("sonnet-4-6"))
}

fn effort_by_default(id: &str, always_enable: bool, lane: &str) -> bool {
    if id.contains("claude-3-") || EFFORT_UNSUPPORTED.contains(&id) {
        return false;
    }
    if always_enable || has_capability(id, "effort") == Some(true) || id == "claude-mythos-5" {
        return true;
    }
    matches!(lane, "firstParty" | "anthropicAws" | "anthropicGoogleCloud" | "foundry" | "mantle")
}

fn effort_lane(model: &str) -> &'static str {
    let provider = crate::tips::provider();
    if provider == "bedrock" && crate::env_registry::env_bool("CLAUDE_CODE_USE_MANTLE") && model.starts_with("anthropic.") {
        return "mantle";
    }
    provider
}

fn env_level_capability(model: &str, capability: &str) -> Option<bool> {
    let id = capability_id(model);
    if env_capability(&id, "effort") == Some(false) {
        return Some(false);
    }
    env_capability(&id, capability).map(|listed| listed && supports_effort(model))
}

pub fn supports_auto_mode(model: &str) -> bool {
    let id = legacy_remap(model).unwrap_or_else(|| capability_id(model));
    if id.contains("claude-3-") || !listed_by_name(&id) {
        return false;
    }
    let oldest_supported = MODEL_ORDER
        .iter()
        .position(|candidate| *candidate == "claude-opus-4-6")
        .unwrap_or(0);
    match MODEL_ORDER.iter().position(|candidate| *candidate == id) {
        Some(index) => index >= oldest_supported,
        None => true,
    }
}

pub fn supports_xhigh(model: &str) -> bool {
    if let Some(pinned) = pinned_capability(model, "xhigh_effort") {
        return pinned;
    }
    if let Some(listed) = env_level_capability(model, "xhigh_effort") {
        return listed;
    }
    if let Some(levels) = served::effort_levels(model) {
        return levels.iter().any(|level| level == "xhigh");
    }
    has_capability(model, "xhigh_effort").unwrap_or(true)
}

pub fn supports_max(model: &str) -> bool {
    if let Some(pinned) = pinned_capability(model, "max_effort") {
        return pinned;
    }
    if let Some(listed) = env_level_capability(model, "max_effort") {
        return listed;
    }
    if let Some(levels) = served::effort_levels(model) {
        return levels.iter().any(|level| level == "max");
    }
    has_capability(model, "max_effort").unwrap_or(true)
}

pub fn default_effort(model: &str) -> String {
    if let Some((level, _)) = crate::effort_command::org_default(model) {
        return clamp_effort(model, level);
    }
    if let Some(level) = served::default_effort(model) {
        return clamp_effort(model, level);
    }
    if let Some(level) = client_data_effort(model) {
        return level;
    }
    clamp_effort(model, info(model).and_then(|row| row.default_effort).unwrap_or("high"))
}

fn client_data_effort(model: &str) -> Option<String> {
    let data = crate::config::client_data_for(Some(model))?;
    let level = data.get("default_effort")?.as_str()?;
    let accepted = match level {
        "xhigh" => supports_xhigh(model),
        "max" => supports_max(model),
        _ => EFFORT_LEVELS.contains(&level),
    };
    accepted.then(|| level.to_string())
}

pub fn full_prompt(model: &str) -> bool {
    if let Some(simple) = crate::env_registry::parse_tri(crate::env_registry::env_str("CLAUDE_CODE_SIMPLE_SYSTEM_PROMPT").as_deref()) {
        return !simple;
    }
    let id = family_alias(model).map_or_else(|| capability_id(model), str::to_string);
    let lower = model.to_ascii_lowercase();
    let eap = lower.match_indices("-eap").any(|(at, _)| matches!(lower[at + 4..].chars().next(), None | Some('[')));
    let full = !(info(&id).is_some_and(|row| row.capabilities.contains(&"lean_prompt")) || eap || id == "claude-mythos-5")
        && (id.contains("claude-3-")
            || matches!(id.as_str(), "claude-haiku-4-5" | "claude-sonnet-4-0" | "claude-sonnet-4-5" | "claude-sonnet-4-6" | "claude-sonnet-5" | "claude-opus-4-0" | "claude-opus-4-1" | "claude-opus-4-5" | "claude-opus-4-6" | "claude-opus-4-7"));
    full && crate::config::growthbook_feature("tengu_velvet_tide") != Some(serde_json::Value::Bool(true))
}

pub fn split_context(model: &str) -> bool {
    supports_mid_conv_system(model)
}

pub fn identity_display(model: &str) -> Option<String> {
    let id = canonical(model);
    if id.starts_with("claude-3-") {
        return Some(
            match id.as_str() {
                "claude-3-5-haiku" => "Claude 3.5 Haiku",
                "claude-3-5-sonnet" => "Claude 3.5 Sonnet",
                "claude-3-7-sonnet" => "Claude 3.7 Sonnet",
                "claude-3-opus" => "Claude 3 Opus",
                _ => return display(model),
            }
            .to_string(),
        );
    }
    display(model)
}

pub fn knowledge_cutoff(model: &str) -> Option<&'static str> {
    // The date of an older model would be false for a newer one.
    if served::predecessor(model).is_some() {
        return None;
    }
    let id = family_alias(model)
        .map(str::to_string)
        .unwrap_or_else(|| capability_id(model));
    match id.as_str() {
        "claude-sonnet-4-0" | "claude-sonnet-4-5" => Some("January 2025"),
        "claude-haiku-4-5" => Some("February 2025"),
        "claude-opus-4-5" | "claude-opus-4-6" => Some("May 2025"),
        "claude-sonnet-4-6" => Some("August 2025"),
        "claude-opus-4-7" | "claude-opus-4-8" | "claude-sonnet-5" | "claude-fable-5"
        | "claude-mythos-5" => Some("January 2026"),
        "claude-opus-5" => Some("May 2026"),
        "claude-opus-5-5" | "claude-sonnet-5-5" | "claude-haiku-5-5" | "claude-fable-5-1"
        | "claude-fable-5-2" | "claude-mythos-5-1" | "claude-mythos-5-2" => Some("June 2026"),
        "claude-opus-5-6" | "claude-sonnet-5-6" => Some("October 2026"),
        _ => None,
    }
}

pub fn knowledge_cutoff_text(model: &str) -> Option<String> {
    knowledge_cutoff(model).map(str::to_string).or_else(|| served::knowledge_cutoff(model))
}

pub fn unknown_model_window(model: &str) -> Option<String> {
    if model.to_ascii_lowercase().ends_with("[1m]") {
        return None;
    }
    if recognized(model) {
        return None;
    }
    if crate::env_registry::env_int("CLAUDE_CODE_MAX_CONTEXT_TOKENS").is_some_and(|tokens| tokens > 0) {
        return None;
    }
    Some(model.to_string())
}

pub fn note_unrecognized_request(model: &str) {
    static CLAIMED: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());
    if crate::transcript::interactive() || recognized(model) {
        return;
    }
    let Ok(mut claimed) = CLAIMED.lock() else { return };
    if claimed.iter().any(|seen| seen == model) {
        return;
    }
    claimed.push(model.to_string());
    eprintln!("[claude-code:unrecognized_model] {}", serde_json::json!({"model": model, "query_source": "sdk"}));
}

pub fn recognized(model: &str) -> bool {
    info(model).is_some() || KNOWN_LEGACY.contains(&canonical(model).as_str())
}

const KNOWN_LEGACY: [&str; 3] = ["claude-3-opus", "claude-3-sonnet", "claude-3-haiku"];

#[derive(Clone, Copy)]
#[repr(usize)]
enum Provider {
    FirstParty = 0,
    Bedrock = 1,
    Vertex = 2,
    Foundry = 3,
    AnthropicAws = 4,
    AnthropicGoogleCloud = 5,
    Mantle = 6,
}

impl Provider {
    fn index(self) -> usize {
        self as usize
    }
}

fn provider() -> Provider {
    if let Some(route) = crate::gateway_signin::idp::active() {
        return if route.provider() == "vertex" { Provider::Vertex } else { Provider::Foundry };
    }
    let set = |name: &str| matches!(crate::runtime_env::var(name), Ok(value) if !value.is_empty());
    if set("CLAUDE_CODE_USE_BEDROCK") {
        Provider::Bedrock
    } else if set("CLAUDE_CODE_USE_FOUNDRY") {
        Provider::Foundry
    } else if set("CLAUDE_CODE_USE_ANTHROPIC_AWS") {
        Provider::AnthropicAws
    } else if set("CLAUDE_CODE_USE_ANTHROPIC_GOOGLE_CLOUD") {
        Provider::AnthropicGoogleCloud
    } else if set("CLAUDE_CODE_USE_MANTLE") {
        Provider::Mantle
    } else if set("CLAUDE_CODE_USE_VERTEX") {
        Provider::Vertex
    } else {
        Provider::FirstParty
    }
}

struct Retirement {
    name: &'static str,
    dates: [Option<&'static str>; 7],
    remapped_to: Option<&'static str>,
}

impl Retirement {
    fn date(&self, provider: Provider) -> Option<&'static str> {
        self.dates[provider.index()]
    }
}

const RETIREMENTS: [(&str, Retirement); 9] = [
    (
        "claude-opus-4-5",
        Retirement {
            name: "Claude Opus 4.5",
            dates: [
                Some("January 22, 2027"),
                None,
                Some("January 22, 2027"),
                Some("January 22, 2027"),
                Some("January 22, 2027"),
                Some("January 22, 2027"),
                None,
            ],
            remapped_to: None,
        },
    ),
    (
        "claude-opus-4-1",
        Retirement {
            name: "Claude Opus 4.1",
            dates: [None, None, None, Some("August 5, 2026"), None, None, None],
            remapped_to: Some("the latest Opus"),
        },
    ),
    (
        "claude-opus-4-0",
        Retirement {
            name: "Claude Opus 4",
            dates: [
                Some("June 15, 2026"),
                Some("May 31, 2026"),
                Some("September 14, 2026"),
                Some("June 15, 2026"),
                None,
                None,
                None,
            ],
            remapped_to: Some("the latest Opus"),
        },
    ),
    (
        "claude-sonnet-4-5",
        Retirement {
            name: "Claude Sonnet 4.5",
            dates: [
                Some("November 30, 2026"),
                None,
                Some("November 30, 2026"),
                Some("November 30, 2026"),
                Some("November 30, 2026"),
                Some("November 30, 2026"),
                None,
            ],
            remapped_to: None,
        },
    ),
    (
        "claude-sonnet-4-0",
        Retirement {
            name: "Claude Sonnet 4",
            dates: [
                Some("June 15, 2026"),
                Some("October 14, 2026"),
                Some("September 14, 2026"),
                Some("June 15, 2026"),
                None,
                None,
                None,
            ],
            remapped_to: None,
        },
    ),
    (
        "claude-3-opus",
        Retirement {
            name: "Claude 3 Opus",
            dates: [
                Some("January 5, 2026"),
                Some("January 15, 2026"),
                Some("January 5, 2026"),
                Some("January 5, 2026"),
                None,
                None,
                None,
            ],
            remapped_to: None,
        },
    ),
    (
        "claude-3-7-sonnet",
        Retirement {
            name: "Claude 3.7 Sonnet",
            dates: [
                Some("February 19, 2026"),
                Some("April 28, 2026"),
                Some("May 11, 2026"),
                Some("February 19, 2026"),
                None,
                None,
                None,
            ],
            remapped_to: None,
        },
    ),
    (
        "claude-3-5-sonnet",
        Retirement {
            name: "Claude 3.5 Sonnet",
            dates: [Some("October 28, 2025"), None, None, None, None, None, None],
            remapped_to: None,
        },
    ),
    (
        "claude-3-5-haiku",
        Retirement {
            name: "Claude 3.5 Haiku",
            dates: [Some("February 19, 2026"), None, None, None, None, None, None],
            remapped_to: None,
        },
    ),
];

fn notice_id(model: &str) -> String {
    let lower = model.trim().to_ascii_lowercase();
    let base = lower.strip_suffix("[1m]").unwrap_or(&lower);
    let base = base.rsplit('/').next().unwrap_or(base);
    let base = match base.rsplit_once(':') {
        Some((head, version)) if version.chars().all(|c| c.is_ascii_digit()) => head,
        _ => base,
    };
    let base = match base.rsplit_once("-v") {
        Some((head, version)) if version.chars().all(|c| c.is_ascii_digit()) => head,
        _ => base,
    };
    // Vertex publishes the same ids under a `@YYYYMMDD` version.
    let base = match base.rsplit_once('@') {
        Some((head, version)) if version.chars().all(|c| c.is_ascii_digit()) => head,
        _ => base,
    };
    let id = canonical(base);
    match id.as_str() {
        "claude-opus-4" => "claude-opus-4-0".to_string(),
        "claude-sonnet-4" => "claude-sonnet-4-0".to_string(),
        _ => id,
    }
}

pub struct Deprecation {
    pub name: &'static str,
    pub remapped_to: Option<&'static str>,
    pub date: Option<&'static str>,
    pub past: bool,
}

pub fn deprecation(model: &str) -> Option<Deprecation> {
    let id = notice_id(model);
    let (_, row) = RETIREMENTS.iter().find(|(key, _)| *key == id)?;
    let date = if crate::tips::provider() == "gateway" { None } else { row.date(provider()) };
    let past = date.map(retired_on).unwrap_or(false);
    if legacy_remap(model).is_some() && row.remapped_to.is_some() {
        return Some(Deprecation {
            name: row.name,
            remapped_to: row.remapped_to,
            date,
            past,
        });
    }
    let date = date?;
    Some(Deprecation {
        name: row.name,
        remapped_to: None,
        date: Some(date),
        past,
    })
}

fn retired_on(date: &str) -> bool {
    let Ok(day) = chrono::NaiveDate::parse_from_str(date, "%B %d, %Y") else { return false };
    let midnight = day.and_hms_opt(0, 0, 0).unwrap_or_default();
    let now = chrono::Utc::now();
    let utc = midnight.and_utc();
    let when = if (now - utc).num_milliseconds().abs() >= 86_400_000 {
        utc
    } else {
        match midnight.and_local_timezone(chrono::Local).earliest() {
            Some(local) => local.with_timezone(&chrono::Utc),
            None => utc,
        }
    };
    when < now
}

pub fn effort_choices(model: &str) -> Vec<&'static str> {
    EFFORT_LEVELS
        .iter()
        .copied()
        .filter(|level| {
            (*level != "max" || supports_max(model)) && (*level != "xhigh" || supports_xhigh(model))
        })
        .collect()
}

pub fn clamp_effort(model: &str, level: &str) -> String {
    match level {
        _ if !EFFORT_LEVELS.contains(&level) => "high".to_string(),
        "max" if !supports_max(model) => "high".to_string(),
        "xhigh" if !supports_xhigh(model) => "high".to_string(),
        level => level.to_string(),
    }
}

pub fn output_limits(model: &str) -> (u32, u32) {
    let compiled = info(model).map(|row| (row.max_output, row.max_output_upper));
    let (mut default, upper) = match (served::output_ceiling(model), compiled) {
        (Some(ceiling), Some((default, _))) => (default.min(ceiling), ceiling),
        (Some(ceiling), None) => (ceiling, ceiling),
        (None, Some(limits)) => limits,
        (None, None) => match pre_catalog_ceiling(model) {
            Some(tokens) => (tokens, tokens),
            None => (32_000, 128_000),
        },
    };
    if let Some(served) = served::default_output(model) {
        default = served.min(upper);
    }
    (default, upper)
}

fn pre_catalog_ceiling(model: &str) -> Option<u32> {
    match family_alias(model).map(str::to_string).unwrap_or_else(|| capability_id(model)).as_str() {
        "claude-3-5-sonnet" | "claude-3-5-haiku" | "claude-3-sonnet" => Some(8_192),
        "claude-3-opus" | "claude-3-haiku" => Some(4_096),
        _ => None,
    }
}

pub fn thinking_budget(model: &str, max_tokens: u32) -> u32 {
    let (_, upper) = output_limits(model);
    max_tokens
        .saturating_sub(1)
        .min(upper.saturating_sub(1))
        .max(1024)
}

pub fn supports_context_management(model: &str) -> bool {
    let id = capability_id(model);
    if env_capability(&id, "context_management") == Some(false) {
        return false;
    }
    !id.contains("claude-3-")
}

pub fn rates(model: &str) -> (f64, f64, f64, f64) {
    match info(model).map(|row| row.pricing) {
        Some("haiku_35") => (0.8, 4.0, 0.08, 1.0),
        Some("haiku_45") => (1.0, 5.0, 0.1, 1.25),
        Some("haiku_55") => (0.1, 0.5, 0.01, 0.125),
        Some("tier_2_10") => (2.0, 10.0, 0.2, 2.5),
        Some("tier_2_10_cache_read_0_10") => (2.0, 10.0, 0.1, 2.5),
        Some("tier_3_15") => (3.0, 15.0, 0.3, 3.75),
        Some("tier_5_25") => (5.0, 25.0, 0.5, 6.25),
        Some("tier_15_75") => (15.0, 75.0, 1.5, 18.75),
        Some("tier_10_50") => (10.0, 50.0, 1.0, 12.5),
        Some("tier_10_50_cache_read_0_25") => (10.0, 50.0, 0.25, 12.5),
        Some("tier_4_20_cache_read_0_20") => (4.0, 20.0, 0.2, 5.0),
        Some("tier_8_40_cache_read_0_20") => (8.0, 40.0, 0.2, 10.0),
        _ => (4.0, 20.0, 0.2, 5.0),
    }
}

pub fn long_context_rates(model: &str, prompt_tokens: u64) -> Option<(f64, f64, f64, f64)> {
    if prompt_tokens > 100_000 && info(model).map(|row| row.pricing) == Some("haiku_55") {
        Some((0.5, 2.5, 0.05, 0.625))
    } else {
        None
    }
}

pub fn cache_write_rates(model: &str, prompt_tokens: u64) -> Option<(f64, f64)> {
    Some(match info(model)?.pricing {
        "haiku_55" if prompt_tokens > 100_000 => (0.625, 1.0),
        "haiku_35" => (1.0, 1.6),
        "haiku_45" => (1.25, 2.0),
        "haiku_55" => (0.125, 0.2),
        "tier_2_10" | "tier_2_10_cache_read_0_10" => (2.5, 4.0),
        "tier_3_15" => (3.75, 6.0),
        "tier_5_25" => (6.25, 10.0),
        "tier_15_75" => (18.75, 30.0),
        "tier_10_50" | "tier_10_50_cache_read_0_25" => (12.5, 20.0),
        "tier_4_20_cache_read_0_20" => (5.0, 8.0),
        "tier_8_40_cache_read_0_20" => (10.0, 16.0),
        _ => return None,
    })
}

pub fn supports_per_turn_effort(model: &str) -> bool {
    has_capability(model, "per_turn_effort") == Some(true)
}

pub fn supports_mid_conv_tool_change(model: &str) -> bool {
    if capability_id(model) == "claude-mythos-5" {
        return true;
    }
    has_capability(model, "mid_conv_tool_change").unwrap_or(true)
}

const MODEL_GENERATIONS: [&str; 10] = [
    "claude-opus-4-0",
    "claude-sonnet-4-0",
    "claude-opus-4-1",
    "claude-sonnet-4-5",
    "claude-haiku-4-5",
    "claude-opus-4-5",
    "claude-opus-4-6",
    "claude-sonnet-4-6",
    "claude-opus-4-7",
    "claude-opus-4-8",
];

pub fn supports_mid_conv_system(model: &str) -> bool {
    if crate::policy_limits::tainted("hipaa") {
        return false;
    }
    if crate::env_registry::env_bool("CLAUDE_CODE_FORCE_MID_CONVERSATION_SYSTEM") {
        return true;
    }
    if let Some(pinned) = pinned_capability(model, "mid_conversation_system") {
        return pinned;
    }
    let id = capability_id(model);
    if id.contains("claude-3-") {
        return false;
    }
    if let Some(listed) = env_capability(&id, "mid_conv_system") {
        return listed;
    }
    match MODEL_GENERATIONS.iter().position(|entry| *entry == id) {
        Some(index) => index >= MODEL_GENERATIONS.len() - 1,
        None => true,
    }
}

pub fn supports_tool_search(model: &str) -> bool {
    !capability_id(model).contains("claude-3-")
}

pub fn is_haiku_family(model: &str) -> bool {
    info(model).map(|row| row.family == "haiku").unwrap_or(false)
}

pub fn transcript_effort(model: &str, effort: &str) -> Option<String> {
    if !supports_effort(model) {
        return None;
    }
    if matches!(crate::effort_command::env_override(), Some(None)) {
        return crate::effort_command::unset_level(model);
    }
    Some(effort::fit(model, effort))
}

pub fn per_turn_effort(model: &str, effort: &str) -> Option<String> {
    if !supports_per_turn_effort(model) {
        return None;
    }
    transcript_effort(model, effort)
}

pub const MODEL_CATALOG: [ModelInfo; 26] = [
    ModelInfo {
        id: "claude-3-5-haiku",
        family: "haiku",
        display: "Haiku 3.5",
        pricing: "haiku_35",
        context_window: 200000,
        max_output: 8192,
        max_output_upper: 8192,
        default_effort: None,
        capabilities: &["total_tokens_reminder","tool_loaded_text"],
    },
    ModelInfo {
        id: "claude-haiku-4-5",
        family: "haiku",
        display: "Haiku 4.5",
        pricing: "haiku_45",
        context_window: 200000,
        max_output: 32000,
        max_output_upper: 64000,
        default_effort: None,
        capabilities: &["context_management","total_tokens_reminder","tool_loaded_text"],
    },
    ModelInfo {
        id: "claude-haiku-5-5",
        family: "haiku",
        display: "Haiku 5.5",
        pricing: "haiku_55",
        context_window: 1000000,
        max_output: 128000,
        max_output_upper: 128000,
        default_effort: Some("medium"),
        capabilities: &["effort","max_effort","xhigh_effort","adaptive_thinking","mid_conv_tool_change","context_management","rejects_disabled_thinking","per_turn_effort","lean_prompt","org_locked_thinking","haiku_5_5_early_stopping_guidance","total_tokens_reminder","tool_loaded_text"],
    },
    ModelInfo {
        id: "claude-3-5-sonnet",
        family: "sonnet",
        display: "Sonnet 3.5",
        pricing: "tier_3_15",
        context_window: 200000,
        max_output: 8192,
        max_output_upper: 8192,
        default_effort: None,
        capabilities: &["total_tokens_reminder","tool_loaded_text"],
    },
    ModelInfo {
        id: "claude-3-7-sonnet",
        family: "sonnet",
        display: "Sonnet 3.7",
        pricing: "tier_3_15",
        context_window: 200000,
        max_output: 32000,
        max_output_upper: 64000,
        default_effort: None,
        capabilities: &["total_tokens_reminder","tool_loaded_text"],
    },
    ModelInfo {
        id: "claude-sonnet-4-0",
        family: "sonnet",
        display: "Sonnet 4",
        pricing: "tier_3_15",
        context_window: 200000,
        max_output: 32000,
        max_output_upper: 64000,
        default_effort: None,
        capabilities: &["context_management","total_tokens_reminder","tool_loaded_text"],
    },
    ModelInfo {
        id: "claude-sonnet-4-5",
        family: "sonnet",
        display: "Sonnet 4.5",
        pricing: "tier_3_15",
        context_window: 200000,
        max_output: 32000,
        max_output_upper: 64000,
        default_effort: None,
        capabilities: &["context_management","total_tokens_reminder","tool_loaded_text"],
    },
    ModelInfo {
        id: "claude-sonnet-4-6",
        family: "sonnet",
        display: "Sonnet 4.6",
        pricing: "tier_3_15",
        context_window: 200000,
        max_output: 32000,
        max_output_upper: 128000,
        default_effort: None,
        capabilities: &["effort","max_effort","adaptive_thinking","context_management","total_tokens_reminder","tool_loaded_text"],
    },
    ModelInfo {
        id: "claude-sonnet-5",
        family: "sonnet",
        display: "Sonnet 5",
        pricing: "tier_2_10",
        context_window: 1000000,
        max_output: 64000,
        max_output_upper: 128000,
        default_effort: Some("high"),
        capabilities: &["effort","max_effort","xhigh_effort","adaptive_thinking","context_management","total_tokens_reminder","tool_loaded_text"],
    },
    ModelInfo {
        id: "claude-sonnet-5-5",
        family: "sonnet",
        display: "Sonnet 5.5",
        pricing: "tier_2_10_cache_read_0_10",
        context_window: 1000000,
        max_output: 128000,
        max_output_upper: 128000,
        default_effort: Some("medium"),
        capabilities: &["effort","max_effort","xhigh_effort","adaptive_thinking","mid_conv_tool_change","context_management","rejects_disabled_thinking","per_turn_effort","per_turn_timing","lean_prompt","refusal_fallback","silent_turn_reminder","org_locked_thinking","tool_loaded_text"],
    },
    ModelInfo {
        id: "claude-sonnet-5-6",
        family: "sonnet",
        display: "Sonnet 5.6",
        pricing: "tier_2_10_cache_read_0_10",
        context_window: 1000000,
        max_output: 128000,
        max_output_upper: 128000,
        default_effort: Some("medium"),
        capabilities: &["effort","max_effort","xhigh_effort","adaptive_thinking","mid_conv_tool_change","context_management","rejects_disabled_thinking","per_turn_effort","per_turn_timing","lean_prompt","refusal_fallback","silent_turn_reminder","org_locked_thinking","tool_loaded_text"],
    },
    ModelInfo {
        id: "claude-opus-4-0",
        family: "opus",
        display: "Opus 4",
        pricing: "tier_15_75",
        context_window: 200000,
        max_output: 32000,
        max_output_upper: 32000,
        default_effort: None,
        capabilities: &["context_management","total_tokens_reminder","tool_loaded_text"],
    },
    ModelInfo {
        id: "claude-opus-4-1",
        family: "opus",
        display: "Opus 4.1",
        pricing: "tier_15_75",
        context_window: 200000,
        max_output: 32000,
        max_output_upper: 32000,
        default_effort: None,
        capabilities: &["context_management","total_tokens_reminder","tool_loaded_text"],
    },
    ModelInfo {
        id: "claude-opus-4-5",
        family: "opus",
        display: "Opus 4.5",
        pricing: "tier_5_25",
        context_window: 200000,
        max_output: 32000,
        max_output_upper: 64000,
        default_effort: None,
        capabilities: &["context_management","total_tokens_reminder","tool_loaded_text"],
    },
    ModelInfo {
        id: "claude-opus-4-6",
        family: "opus",
        display: "Opus 4.6",
        pricing: "tier_5_25",
        context_window: 200000,
        max_output: 64000,
        max_output_upper: 128000,
        default_effort: None,
        capabilities: &["effort","max_effort","adaptive_thinking","context_management","total_tokens_reminder","tool_loaded_text"],
    },
    ModelInfo {
        id: "claude-opus-4-7",
        family: "opus",
        display: "Opus 4.7",
        pricing: "tier_5_25",
        context_window: 1000000,
        max_output: 64000,
        max_output_upper: 128000,
        default_effort: Some("xhigh"),
        capabilities: &["effort","max_effort","xhigh_effort","adaptive_thinking","context_management","total_tokens_reminder","tool_loaded_text"],
    },
    ModelInfo {
        id: "claude-opus-4-8",
        family: "opus",
        display: "Opus 4.8",
        pricing: "tier_5_25",
        context_window: 1000000,
        max_output: 64000,
        max_output_upper: 128000,
        default_effort: Some("high"),
        capabilities: &["effort","max_effort","xhigh_effort","adaptive_thinking","mid_conv_tool_change","context_management","lean_prompt","total_tokens_reminder","tool_loaded_text","send_user_file_input_whole"],
    },
    ModelInfo {
        id: "claude-opus-5",
        family: "opus",
        display: "Opus 5",
        pricing: "tier_5_25",
        context_window: 1000000,
        max_output: 64000,
        max_output_upper: 128000,
        default_effort: Some("high"),
        capabilities: &["effort","max_effort","xhigh_effort","adaptive_thinking","mid_conv_tool_change","context_management","thinking_disabled_effort_cap","fast_mode","lean_prompt","refusal_fallback","opus_5_prompt_bundle","total_tokens_reminder","tool_loaded_text","send_user_file_input_whole"],
    },
    ModelInfo {
        id: "claude-opus-5-5",
        family: "opus",
        display: "Opus 5.5",
        pricing: "tier_4_20_cache_read_0_20",
        context_window: 1000000,
        max_output: 128000,
        max_output_upper: 128000,
        default_effort: Some("medium"),
        capabilities: &["effort","max_effort","xhigh_effort","adaptive_thinking","rejects_disabled_thinking","mid_conv_tool_change","per_turn_effort","per_turn_timing","context_management","fast_mode","lean_prompt","refusal_fallback","opus_5_5_prompt_bundle","tool_loaded_text","artifact_design_cards"],
    },
    ModelInfo {
        id: "claude-opus-5-6",
        family: "opus",
        display: "Opus 5.6",
        pricing: "tier_4_20_cache_read_0_20",
        context_window: 1000000,
        max_output: 128000,
        max_output_upper: 128000,
        default_effort: Some("medium"),
        capabilities: &["effort","max_effort","xhigh_effort","adaptive_thinking","rejects_disabled_thinking","mid_conv_tool_change","per_turn_effort","per_turn_timing","context_management","vertex_fast_mode","lean_prompt","refusal_fallback","opus_5_5_prompt_bundle","tool_loaded_text","artifact_design_cards"],
    },
    ModelInfo {
        id: "claude-fable-5",
        family: "fable",
        display: "Fable 5",
        pricing: "tier_10_50",
        context_window: 1000000,
        max_output: 64000,
        max_output_upper: 128000,
        default_effort: Some("high"),
        capabilities: &["effort","max_effort","xhigh_effort","adaptive_thinking","rejects_disabled_thinking","mid_conv_tool_change","context_management","lean_prompt","fable_5_mitigations","refusal_fallback","total_tokens_reminder","tool_loaded_text"],
    },
    ModelInfo {
        id: "claude-fable-5-1",
        family: "fable",
        display: "Fable 5.1",
        pricing: "tier_10_50_cache_read_0_25",
        context_window: 1000000,
        max_output: 64000,
        max_output_upper: 128000,
        default_effort: Some("high"),
        capabilities: &["effort","max_effort","xhigh_effort","adaptive_thinking","rejects_disabled_thinking","mid_conv_tool_change","per_turn_effort","per_turn_timing","context_management","lean_prompt","fable_5_mitigations","refusal_fallback","fable_5_1_prompt_bundle","total_tokens_reminder","tool_loaded_text"],
    },
    ModelInfo {
        id: "claude-fable-5-2",
        family: "fable",
        display: "Fable 5.2",
        pricing: "tier_8_40_cache_read_0_20",
        context_window: 1000000,
        max_output: 128000,
        max_output_upper: 128000,
        default_effort: Some("medium"),
        capabilities: &["effort","max_effort","xhigh_effort","adaptive_thinking","rejects_disabled_thinking","mid_conv_tool_change","per_turn_effort","per_turn_timing","context_management","fast_mode","vertex_fast_mode","lean_prompt","script_output_cost","refusal_fallback","org_locked_thinking","fable_5_2_prompt_bundle"],
    },
    ModelInfo {
        id: "claude-mythos-5",
        family: "mythos",
        display: "Mythos 5",
        pricing: "tier_10_50",
        context_window: 1000000,
        max_output: 64000,
        max_output_upper: 128000,
        default_effort: None,
        capabilities: &["total_tokens_reminder","tool_loaded_text"],
    },
    ModelInfo {
        id: "claude-mythos-5-1",
        family: "mythos",
        display: "Mythos 5.1",
        pricing: "tier_10_50_cache_read_0_25",
        context_window: 1000000,
        max_output: 64000,
        max_output_upper: 128000,
        default_effort: Some("high"),
        capabilities: &["effort","max_effort","xhigh_effort","adaptive_thinking","rejects_disabled_thinking","mid_conv_tool_change","per_turn_timing","context_management","lean_prompt","fable_5_mitigations","fable_5_1_prompt_bundle","total_tokens_reminder","tool_loaded_text"],
    },
    ModelInfo {
        id: "claude-mythos-5-2",
        family: "mythos",
        display: "Mythos 5.2",
        pricing: "tier_8_40_cache_read_0_20",
        context_window: 1000000,
        max_output: 128000,
        max_output_upper: 128000,
        default_effort: Some("medium"),
        capabilities: &["effort","max_effort","xhigh_effort","adaptive_thinking","rejects_disabled_thinking","mid_conv_tool_change","per_turn_effort","per_turn_timing","context_management","fast_mode","vertex_fast_mode","lean_prompt","org_locked_thinking","fable_5_2_prompt_bundle"],
    },
];

#[cfg(test)]
mod layout_tests {
    use super::split_context;

    #[test]
    fn sonnet_and_haiku_55_can_use_auto_mode() {
        for model in ["claude-haiku-5-5", "claude-sonnet-5-5"] {
            assert!(super::supports_auto_mode(model), "{model}");
        }
        assert!(!super::supports_auto_mode("claude-haiku-4-5"));
    }

    #[test]
    fn only_models_from_opus_4_8_on_take_system_turns() {
        for model in ["claude-haiku-4-5", "claude-sonnet-4-5", "claude-sonnet-4-6", "claude-opus-4-7", "claude-3-5-haiku-20241022"] {
            assert!(!split_context(model), "{model}");
        }
        for model in ["claude-opus-4-8", "claude-sonnet-5", "claude-opus-5-5", "claude-haiku-5-5"] {
            assert!(split_context(model), "{model}");
        }
    }
}

#[cfg(test)]
mod output_limit_tests {
    use super::output_limits;

    #[test]
    fn an_unrecognised_model_starts_at_32k_and_may_continue_to_128k() {
        assert_eq!(output_limits("acme-model-x"), (32_000, 128_000));
        assert_eq!(output_limits("claude-3-opus-20240229"), (4_096, 4_096));
    }
}

#[cfg(test)]
mod effort_switch_tests {
    use super::*;

    #[test]
    fn always_enable_effort_reaches_unknown_models_but_not_the_old_ones() {
        assert!(!effort_by_default("acme-model-x", false, "bedrock"));
        assert!(!effort_by_default("acme-model-x", false, "vertex"));
        assert!(effort_by_default("acme-model-x", false, "firstParty"));
        assert!(effort_by_default("acme-model-x", false, "mantle"));
        assert!(effort_by_default("acme-model-x", true, "bedrock"));
        assert!(!effort_by_default("claude-sonnet-4-5", true, "firstParty"));
        assert!(!effort_by_default("claude-3-7-sonnet", true, "firstParty"));
        assert!(effort_by_default("claude-opus-4-6", false, "bedrock"));
    }

    #[test]
    fn org_caps_hold_auto_unset_and_numeric_turn_effort() {
        const TEST: &str = "model::effort_switch_tests::org_caps_hold_auto_unset_and_numeric_turn_effort";
        if crate::runtime_env::var_os("EFFORT_CAP_CHILD").is_none() {
            let dir = std::env::temp_dir().join(format!("effort-cap-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir(&dir).unwrap();
            let cache = serde_json::json!({"modelAccessCache": [
                {"apiName": "claude-haiku-5-5", "entitled": true, "maxEffortLevel": "low"},
                {"apiName": "claude-fable-5-1", "entitled": true, "maxEffortLevel": "medium"},
                {"apiName": "claude-sonnet-5-5", "entitled": true, "maxEffortLevel": "high"}
            ]});
            std::fs::write(dir.join(".claude.json"), cache.to_string()).unwrap();
            for raw in ["auto", "unset", "32000"] {
                let status = std::process::Command::new(std::env::current_exe().unwrap())
                    .args(["--exact", TEST])
                    .env_clear()
                    .env("HOME", &dir)
                    .env("CLAUDE_CONFIG_DIR", &dir)
                    .env("CLAUDE_CODE_EFFORT_LEVEL", raw)
                    .env("EFFORT_CAP_CHILD", "1")
                    .current_dir(&dir)
                    .status()
                    .unwrap();
                assert!(status.success(), "{raw}");
            }
            std::fs::remove_dir_all(dir).unwrap();
            return;
        }

        let raw = crate::runtime_env::var("CLAUDE_CODE_EFFORT_LEVEL").unwrap();
        let numeric = raw == "32000";
        let session = if numeric { raw.as_str() } else { "max" };
        for (model, expected) in [
            ("claude-haiku-5-5", Some("low")),
            ("claude-fable-5-1", Some("medium")),
            ("claude-sonnet-5-5", numeric.then_some("high")),
            ("claude-haiku-4-5", None),
        ] {
            assert_eq!(transcript_effort(model, session).as_deref(), expected, "{model}: {raw}");
            assert_eq!(per_turn_effort(model, session).as_deref(), expected, "{model}: {raw}");
        }
    }

    #[test]
    fn disable_adaptive_thinking_holds_only_the_4_6_models() {
        assert!(budgeted_by_env("claude-opus-4-6", true));
        assert!(budgeted_by_env("claude-sonnet-4-6", true));
        assert!(!budgeted_by_env("claude-opus-4-7", true));
        assert!(!budgeted_by_env("claude-opus-4-6", false));
    }
}

#[cfg(test)]
mod offered_label_tests {
    use super::*;

    fn row(value: &str, label: &str) -> PickerRow {
        PickerRow { value: value.into(), label: label.into(), desc: "From gateway".into(), disabled: false, overflow: false }
    }

    #[test]
    fn an_opusplan_option_survives_the_sonnet_row_it_runs_outside_plan_mode() {
        let picker = serde_json::json!({"options":[{"model":"opusplan","label":"Plan with Opus"},{"model":"opusplan"}]});
        let rows = curated_rows_in(vec![row("sonnet", "Sonnet")], &picker, true);
        assert_eq!(rows.iter().map(|r| (r.value.as_str(), r.label.as_str(), r.disabled)).collect::<Vec<_>>(),
            [("sonnet", "Sonnet", false), ("opusplan", "Plan with Opus", false)]);
    }

    #[test]
    fn a_model_only_the_gateway_or_the_bootstrap_offers_takes_their_label() {
        let gateway = [row("acme-claude-1", "Acme Claude"), row("claude-opus-5-5-gw", "claude-opus-5-5-gw"), row("bare-id", "bare-id")];
        let options = || vec![("team-model".to_string(), "Team Model".to_string()), ("acme-claude-1".to_string(), "Not this".to_string())];
        assert_eq!(offered_label_in("acme-claude-1[1m]", &gateway, options), Some("Acme Claude".into()));
        assert_eq!(offered_label_in("bare-id", &gateway, options), Some("bare-id".into()));
        assert_eq!(offered_label_in("team-model", &gateway, options), Some("Team Model".into()));
        assert_eq!(offered_label_in("Acme-Claude-1", &gateway, options), None);
        assert_eq!(offered_label_in("nobody-model", &gateway, options), None);
        assert_eq!(offered_label_in("claude-opus-4-8", &[row("claude-opus-4-8", "claude-opus-4-8")], Vec::new), display("claude-opus-4-8"));
        assert_eq!(offered_label("claude-opus-4-8"), None);
        assert_eq!(offered_label("us.anthropic.claude-haiku-4-5-20251001-v1:0[1m]"), None);
    }
}

#[cfg(test)]
mod place_fable_tests {
    use super::*;

    fn rows(values: &[&str]) -> Vec<PickerRow> {
        values.iter().map(|value| PickerRow { value: value.to_string(), label: String::new(), desc: String::new(), disabled: false, overflow: false }).collect()
    }

    fn placed(values: &[&str], default_model: &str) -> Vec<String> {
        let mut list = rows(values);
        place_fable(&mut list, rows(&["fable"]).remove(0), default_model, false);
        list.into_iter().map(|row| row.value).collect()
    }

    #[test]
    fn fable_follows_default_and_the_leading_rows_of_the_default_models_family() {
        let lineup = ["", "claude-sonnet-5-5", "claude-sonnet-4-6", "claude-opus-5-5", "claude-haiku-5-5"];
        assert_eq!(placed(&lineup, "claude-opus-5-5[1m]"), ["", "fable", "claude-sonnet-5-5", "claude-sonnet-4-6", "claude-opus-5-5", "claude-haiku-5-5"]);
        assert_eq!(placed(&lineup, "claude-sonnet-5-5"), ["", "claude-sonnet-5-5", "claude-sonnet-4-6", "fable", "claude-opus-5-5", "claude-haiku-5-5"]);
    }

    #[test]
    fn a_pinned_alias_row_up_front_carries_fable_past_its_family() {
        let pinned = ["", "sonnet", "claude-sonnet-4-6", "opus", "claude-haiku-5-5"];
        assert_eq!(placed(&pinned, "claude-opus-5-5"), ["", "sonnet", "claude-sonnet-4-6", "fable", "opus", "claude-haiku-5-5"]);
    }
}
