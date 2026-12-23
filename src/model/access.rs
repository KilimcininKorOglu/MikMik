use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;
use std::time::{Duration, Instant};

use parking_lot::Mutex;

use serde_json::{Map, Value};

use crate::plan_model::pair;

const RECHECK_WINDOW: Duration = Duration::from_secs(600);

#[derive(Default)]
struct Reprobes {
    confirmed: HashMap<String, Instant>,
    overturned: HashMap<String, Instant>,
    honored: HashSet<String>,
    refused: HashSet<String>,
    contested: HashMap<String, Option<Instant>>,
    generation: u64,
    notices: Vec<String>,
}

impl Reprobes {
    fn contests(&self, key: &str) -> bool {
        self.contested.get(key).is_some_and(|until| until.is_none_or(|until| until > Instant::now()))
    }
}

static REPROBES: LazyLock<Mutex<Reprobes>> = LazyLock::new(Mutex::default);

const CONTEST_WINDOW: Duration = Duration::from_secs(60);

pub fn credentials_changed() {
    let mut reprobes = REPROBES.lock();
    let generation = reprobes.generation.wrapping_add(1);
    *reprobes = Reprobes { generation, notices: std::mem::take(&mut reprobes.notices), ..Reprobes::default() };
    drop(reprobes);
    VALIDATED.lock().clear();
    *ORG_DEFAULT.lock() = None;
}

static RESTRICTED_START: Mutex<Option<(String, String)>> = Mutex::new(None);

pub fn note_restricted_start(requested: &str, effective: &str) {
    *RESTRICTED_START.lock() = Some((requested.to_string(), effective.to_string()));
}

pub fn restricted_start_text() -> Option<String> {
    let guard = RESTRICTED_START.lock();
    let (requested, effective) = guard.as_ref()?;
    let changed = crate::requested_model_id(requested) != *effective;
    changed.then(|| restricted_text(requested, effective))
}

pub fn take_restricted_start() -> Option<String> {
    let text = restricted_start_text();
    RESTRICTED_START.lock().take();
    text
}

pub fn restricted_notice(current: &str) -> Option<String> {
    let requested = RESTRICTED_START.lock().as_ref()?.0.clone();
    let typed = strip_1m(&lower(&requested)).to_string();
    let mode_alias = pair(&typed).is_some() || matches!(typed.as_str(), "haiku" | "best");
    if !mode_alias && resolve(&requested).to_lowercase() == current.to_lowercase() {
        return None;
    }
    Some(restricted_text(&requested, current))
}

const FAMILIES: [&str; 4] = ["sonnet", "opus", "haiku", "fable"];
pub(crate) const ALIASES: [&str; 11] =
    ["sonnet", "opus", "haiku", "fable", "best", "sonnet[1m]", "opus[1m]", "fable[1m]", "opusplan", "fableplan", "fablesonnet"];
const REGIONS: [&str; 7] = ["us", "eu", "apac", "jp", "au", "us-gov", "global"];
const LEGACY: [&str; 4] = ["claude-opus-4-20250514", "claude-opus-4-1-20250805", "claude-opus-4-0", "claude-opus-4-1"];

fn strip_1m(model: &str) -> &str {
    let len = model.len();
    if len >= 4 && model.is_char_boundary(len - 4) && model[len - 4..].eq_ignore_ascii_case("[1m]") {
        &model[..len - 4]
    } else {
        model
    }
}

fn strip_tags(model: &str) -> String {
    let mut out = model.to_string();
    for tag in ["[1m]", "[2m]", "[1M]", "[2M]"] {
        out = out.replace(tag, "");
    }
    out
}

fn same(a: &str, b: &str) -> bool {
    strip_1m(a).to_lowercase() == strip_1m(b).to_lowercase()
}

fn lower(model: &str) -> String {
    model.trim().to_lowercase()
}

fn is_family(model: &str) -> bool {
    FAMILIES.contains(&model)
}

fn is_alias(model: &str) -> bool {
    ALIASES.contains(&model)
}

pub(super) fn serves_catalog() -> bool {
    matches!(super::provider(), super::Provider::FirstParty | super::Provider::AnthropicAws | super::Provider::AnthropicGoogleCloud)
}

fn has_word(text: &str, word: &str) -> bool {
    if word.is_empty() {
        return false;
    }
    let bytes = text.as_bytes();
    let mut from = 0;
    while let Some(found) = text[from..].find(word) {
        let at = from + found;
        let end = at + word.len();
        let before = at == 0 || !bytes[at - 1].is_ascii_alphanumeric();
        let after = end == bytes.len() || !bytes[end].is_ascii_alphanumeric();
        if before && after {
            return true;
        }
        from = at + 1;
        if from >= text.len() {
            break;
        }
    }
    false
}

fn extends(model: &str, prefix: &str) -> bool {
    model.starts_with(prefix) && (model.len() == prefix.len() || model.as_bytes()[prefix.len()] == b'-')
}

fn resolve(model: &str) -> String {
    let trimmed = model.trim();
    let lowered = trimmed.to_lowercase();
    let base = strip_1m(&lowered);
    if let Some(pair) = pair(base) {
        let run = super::family_default(pair.run);
        return if lowered.ends_with("[1m]") { format!("{run}[1m]") } else { run };
    }
    if base == "best" {
        let fable = super::family_default("fable");
        return if allowed(&fable) { fable } else { super::family_default("opus") };
    }
    crate::requested_model_id(trimmed)
}

/// The model an alias stands for when no environment variable names another one.
fn builtin(model: &str) -> Option<String> {
    let base = strip_1m(model);
    let base = pair(base).map_or(base, |pair| pair.run);
    let latest = super::newest;
    match base {
        "opus" | "best" => latest("opus"),
        "sonnet" => latest("sonnet"),
        "haiku" => latest("haiku"),
        "fable" => latest("fable"),
        _ => {
            let id = if base.starts_with("claude-") { base.to_string() } else { format!("claude-{base}") };
            (serves_catalog() && LEGACY.contains(&id.as_str())).then(|| latest("opus")).flatten()
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
struct ModelId {
    family: String,
    major: u32,
    minor: Option<u32>,
    legacy_order: bool,
    base: String,
    trailer: Option<String>,
}

impl ModelId {
    fn spelled(&self) -> String {
        let version = match self.minor {
            Some(minor) if minor != 0 => format!("{}-{minor}", self.major),
            _ => self.major.to_string(),
        };
        let head = if self.legacy_order { format!("claude-{version}-{}", self.family) } else { format!("claude-{}-{version}", self.family) };
        format!("{head}{}", self.trailer.as_deref().unwrap_or(""))
    }
}

fn number(text: &str) -> Option<(u32, usize)> {
    let digits = text.bytes().take_while(u8::is_ascii_digit).count();
    (1..=2).contains(&digits).then(|| text[..digits].parse().ok().map(|n| (n, digits))).flatten()
}

fn parse_head(id: &str) -> Option<ModelId> {
    let rest = id.strip_prefix("claude-")?;
    let letters = rest.bytes().take_while(u8::is_ascii_lowercase).count();
    if letters > 0 {
        let family = &rest[..letters];
        let after = rest[letters..].strip_prefix('-')?;
        let (major, used) = number(after)?;
        let mut end = 7 + letters + 1 + used;
        let mut minor = None;
        if let Some(tail) = after[used..].strip_prefix('-') {
            if let Some((value, more)) = number(tail) {
                minor = Some(value);
                end += 1 + more;
            }
        }
        return Some(ModelId { family: family.into(), major, minor, legacy_order: false, base: id[..end].into(), trailer: None });
    }
    let (major, used) = number(rest)?;
    let mut at = used;
    let mut minor = None;
    if let Some(tail) = rest[at..].strip_prefix('-') {
        if let Some((value, more)) = number(tail) {
            if tail[more..].starts_with('-') {
                minor = Some(value);
                at += 1 + more;
            }
        }
    }
    let tail = rest[at..].strip_prefix('-')?;
    let letters = tail.bytes().take_while(u8::is_ascii_lowercase).count();
    if letters == 0 {
        return None;
    }
    let end = 7 + at + 1 + letters;
    Some(ModelId { family: tail[..letters].into(), major, minor, legacy_order: true, base: id[..end].into(), trailer: None })
}

fn plain_suffix(tail: &str) -> bool {
    let mut rest = tail;
    for word in ["-fast", "-latest"] {
        if let Some(after) = rest.strip_prefix(word) {
            rest = after;
            break;
        }
    }
    let digits = |text: &str, min: usize, max: usize| {
        let n = text.bytes().take_while(u8::is_ascii_digit).count();
        (min..=max).contains(&n).then_some(n)
    };
    if let Some(after) = rest.strip_prefix("-v") {
        if let Some(n) = digits(after, 1, 3) {
            if let Some(date) = after[n..].strip_prefix('@') {
                if date.len() >= 8 && digits(date, 8, 8).is_some() {
                    rest = &date[8..];
                }
            }
        }
    }
    if rest.len() >= 9 && (rest.starts_with('-') || rest.starts_with('@')) && digits(&rest[1..], 8, 8).is_some() {
        rest = &rest[9..];
    }
    if let Some(after) = rest.strip_prefix("-v") {
        if let Some(n) = digits(after, 1, 3) {
            let mut left = &after[n..];
            if let Some(colon) = left.strip_prefix(':') {
                if let Some(m) = digits(colon, 1, 3) {
                    left = &colon[m..];
                }
            }
            rest = left;
        }
    }
    rest.is_empty()
}

pub(crate) fn plain_claude_id(model: &str) -> bool {
    parse_id(model).is_some_and(|id| id.trailer.is_none())
}

fn parse_id(model: &str) -> Option<ModelId> {
    let mut id = lower(model);
    if id.is_empty() || id.chars().any(char::is_whitespace) {
        return None;
    }
    for tag in ["[1m]", "[2m]"] {
        if let Some(base) = id.strip_suffix(tag) {
            id = base.to_string();
            break;
        }
    }
    if let Some(slash) = id.rfind('/') {
        id = id[slash + 1..].to_string();
    }
    if let Some(after) = id.strip_prefix("anthropic.claude-") {
        id = format!("claude-{after}");
    } else if let Some((region, after)) = id.split_once('.') {
        if !region.is_empty() && region.bytes().all(|b| b.is_ascii_lowercase() || b == b'-') && after.starts_with("anthropic.claude-") {
            if !REGIONS.contains(&region) {
                return None;
            }
            id = after["anthropic.".len()..].to_string();
        }
    }
    let mut parsed = parse_head(&id)?;
    let tail = &id[parsed.base.len()..];
    if !tail.is_empty() && !tail.starts_with(['-', '@']) {
        return None;
    }
    if !plain_suffix(tail) {
        parsed.trailer = Some(tail.to_string());
    }
    Some(parsed)
}

fn covers(entry: &ModelId, id: &ModelId) -> bool {
    if entry.family != id.family || entry.major != id.major {
        return false;
    }
    if entry.minor.is_some_and(|minor| id.minor.unwrap_or(0) != minor) {
        return false;
    }
    match &entry.trailer {
        None => true,
        Some(trailer) => {
            let theirs = id.trailer.as_deref().unwrap_or("");
            theirs == trailer || theirs.starts_with(&format!("{trailer}-"))
        }
    }
}

enum Deny {
    Family(String),
    Model(ModelId),
    Literal(String),
}

fn deny_entry(entry: &str) -> Option<Deny> {
    let lowered = lower(entry);
    let name = strip_tags(&lowered).trim().to_string();
    if name.is_empty() || is_alias(&name) && !is_family(&name) || name == "default" {
        return None;
    }
    if is_family(&name) {
        return Some(Deny::Family(name));
    }
    let spelled = if parse_id(&name).is_some() || name.starts_with("claude-") { name.clone() } else { format!("claude-{name}") };
    let parsed = parse_id(&name).or_else(|| (spelled != name).then(|| parse_id(&spelled)).flatten());
    Some(match parsed {
        Some(id) => Deny::Model(id),
        None => Deny::Literal(name),
    })
}

enum Allow {
    Ignored,
    Family(String),
    Model { id: ModelId, latest: bool },
    Literal,
}

fn allow_entry(entry: &str) -> Allow {
    let lowered = lower(entry);
    let name = strip_1m(&lowered);
    if name.is_empty() {
        return Allow::Ignored;
    }
    if is_family(name) {
        return Allow::Family(name.into());
    }
    if let Some(family) = name.strip_prefix("claude-").filter(|family| is_family(family)) {
        return Allow::Family(family.into());
    }
    if is_alias(name) || name == "default" {
        return Allow::Ignored;
    }
    let spelled = if parse_id(name).is_some() || name.starts_with("claude-") { name.to_string() } else { format!("claude-{name}") };
    match parse_id(&spelled) {
        Some(id) => {
            let latest = is_latest(&spelled, &id);
            Allow::Model { id, latest }
        }
        None => Allow::Literal,
    }
}

fn is_latest(spelled: &str, id: &ModelId) -> bool {
    id.trailer.is_none() && spelled.rfind(&id.base).is_some_and(|at| spelled[at + id.base.len()..].starts_with("-latest"))
}

fn narrowed(family: &str, list: &[String]) -> bool {
    list.iter().filter(|entry| !is_alias(entry)).any(|entry| {
        entry.find(family).is_some_and(|at| {
            let end = at + family.len();
            end == entry.len() || entry.as_bytes()[end] == b'-'
        })
    })
}

struct Settings {
    available: Option<Vec<String>>,
    overrides: Map<String, Value>,
    policy: Map<String, Value>,
    paired: Option<Map<String, Value>>,
    deny_overrides: Option<Map<String, Value>>,
    unentitled: HashSet<String>,
}

fn strings(value: &Value) -> Vec<String> {
    value.as_array().map(|items| items.iter().filter_map(|item| item.as_str().map(str::to_string)).collect()).unwrap_or_default()
}

fn entitlement_key(model: &str) -> String {
    let name = strip_1m(&lower(model)).to_string();
    if let Some(id) = parse_id(&name) {
        return id.spelled();
    }
    let canonical = super::canonical(&name);
    parse_id(&canonical).map_or(canonical, |id| id.spelled())
}

fn access_rows() -> Vec<(String, bool)> {
    let root = crate::config::read_global_root();
    let rows = root.get("modelAccessCache").and_then(Value::as_array).cloned().unwrap_or_default();
    rows.iter()
        .filter_map(|row| Some((row.get("apiName")?.as_str()?.to_string(), row.get("entitled")?.as_bool()?)))
        .collect()
}

fn deny_keys<'a>(rows: impl IntoIterator<Item = &'a (String, bool)>) -> HashSet<String> {
    rows.into_iter().filter(|(_, entitled)| !entitled).map(|(name, _)| entitlement_key(name)).collect()
}

fn unentitled() -> HashSet<String> {
    if !matches!(super::provider(), super::Provider::FirstParty) {
        return HashSet::new();
    }
    let mut keys = deny_keys(&access_rows());
    if keys.is_empty() {
        return keys;
    }
    let reprobes = REPROBES.lock();
    keys.retain(|key| reprobes.overturned.get(key).is_none_or(|at| at.elapsed() >= RECHECK_WINDOW) && !reprobes.contests(key));
    keys
}

impl Settings {
    fn load() -> Settings {
        let host = crate::config::env_flag("CLAUDE_CODE_PROVIDER_MANAGED_BY_HOST") == Some(true);
        let merged = |key: &str, skip_policy: bool| {
            let mut value: Option<Value> = None;
            let mut policy = None;
            for (source, own) in crate::config::setting_by_source(key) {
                if source == "policySettings" {
                    policy = Some(own.clone());
                    if skip_policy {
                        continue;
                    }
                }
                value = Some(crate::managed_settings::merge_setting(key, value.as_ref(), &own));
            }
            (value, policy)
        };
        let (available, policy_available) = merged("availableModels", false);
        let (overrides, policy_overrides) = merged("modelOverrides", host);
        let mut policy = Map::new();
        for key in ["availableModelsMatch", "deniedModels", "enforceAvailableModels"] {
            if let Some((_, value)) = crate::config::setting_by_source(key).into_iter().find(|(source, _)| source == "policySettings") {
                policy.insert(key.into(), value);
            }
        }
        if let Some(value) = &policy_available {
            policy.insert("availableModels".into(), value.clone());
        }
        let policy_overrides = policy_overrides.and_then(|value| value.as_object().cloned());
        let (paired, deny_overrides) = if host {
            (policy_available.is_some().then(|| policy_overrides.clone()).flatten(), policy_overrides)
        } else {
            if let Some(map) = policy_overrides {
                policy.insert("modelOverrides".into(), Value::Object(map));
            }
            (None, None)
        };
        Settings {
            available: policy_available.or(available).map(|value| strings(&value)),
            overrides: overrides.and_then(|value| value.as_object().cloned()).unwrap_or_default(),
            policy,
            paired,
            deny_overrides,
            unentitled: unentitled(),
        }
    }

    fn exact(&self) -> bool {
        self.policy.get("availableModelsMatch").and_then(Value::as_str) == Some("exact")
    }

    fn policy_overrides(&self) -> Map<String, Value> {
        self.policy.get("modelOverrides").and_then(Value::as_object).cloned().unwrap_or_default()
    }

    fn listed_overrides(&self) -> Map<String, Value> {
        match self.policy.get("modelOverrides").and_then(Value::as_object) {
            Some(map) => map.clone(),
            None => self.paired.clone().unwrap_or_default(),
        }
    }

    fn deny_maps(&self) -> Vec<Map<String, Value>> {
        let policy = self.policy.get("modelOverrides").and_then(Value::as_object).cloned();
        [policy, self.paired.clone(), self.deny_overrides.clone()].into_iter().flatten().collect()
    }

    fn entitlement_maps(&self) -> impl Iterator<Item = &Map<String, Value>> {
        std::iter::once(&self.overrides).chain(self.paired.as_ref())
    }

    fn denies(&self) -> Vec<Deny> {
        self.policy.get("deniedModels").map(strings).unwrap_or_default().iter().filter_map(|entry| deny_entry(entry)).collect()
    }

    fn enforced(&self) -> Option<(Vec<String>, Map<String, Value>)> {
        if self.policy.get("enforceAvailableModels") != Some(&Value::Bool(true)) {
            return None;
        }
        let list = self.policy.get("availableModels").map(strings)?;
        (!list.is_empty()).then(|| (list, self.policy_overrides()))
    }
}

fn unmap(model: &str, overrides: &Map<String, Value>) -> String {
    overrides
        .iter()
        .find(|(_, target)| target.as_str().is_some_and(|target| same(target, model)))
        .map(|(name, _)| name.clone())
        .unwrap_or_else(|| model.to_string())
}

#[derive(Clone, Copy, Default)]
struct Check<'a> {
    allowlist: Option<&'a [String]>,
    overrides: Option<&'a Map<String, Value>>,
    env_free: bool,
    ignore_overrides: bool,
    skip_entitlements: bool,
}

fn refused_entitlement(model: &str, settings: &Settings) -> bool {
    refused_among(model, &settings.unentitled, settings)
}

fn refused_among(model: &str, keys: &HashSet<String>, settings: &Settings) -> bool {
    if keys.is_empty() {
        return false;
    }
    let name = strip_1m(&lower(model)).to_string();
    let mut names = vec![name.clone()];
    if is_alias(&name) {
        names.push(strip_1m(&resolve(&name)).to_string());
    }
    names.iter().any(|name| {
        keys.contains(&entitlement_key(name))
            || settings.entitlement_maps().any(|map| {
                map.iter().any(|(key, target)| target.as_str().is_some_and(|target| same(target, name)) && keys.contains(&entitlement_key(key)))
            })
    })
}

fn spelled_id(model: &str, overrides: Option<&Map<String, Value>>) -> Option<ModelId> {
    let named = overrides.map(|map| unmap(model, map)).unwrap_or_else(|| model.to_string());
    parse_id(&super::canonical(&named))
}

fn deny_matches(entry: &Deny, name: &str, id: Option<&ModelId>) -> bool {
    match entry {
        Deny::Literal(value) => name == value,
        Deny::Family(family) => id.is_some_and(|id| &id.family == family) || has_word(name, family),
        Deny::Model(entry) => id.is_some_and(|id| covers(entry, id)),
    }
}

pub(crate) fn denied_as_typed(model: &str, entries: &[String]) -> bool {
    let name = strip_tags(model.trim()).to_lowercase();
    let id = parse_id(&name);
    entries.iter().filter_map(|entry| deny_entry(entry)).any(|entry| deny_matches(&entry, &name, id.as_ref()))
}

pub(crate) fn exact_entry_names(model: &str, entry: &str) -> bool {
    match allow_entry(entry) {
        Allow::Family(_) => true,
        Allow::Model { id, latest } => parse_id(model).is_some_and(|parsed| {
            parsed.family == id.family
                && parsed.legacy_order == id.legacy_order
                && parsed.major == id.major
                && parsed.minor.unwrap_or(0) == id.minor.unwrap_or(0)
                && parsed.trailer == id.trailer
                && (!is_latest(model, &parsed) || latest)
        }),
        Allow::Ignored | Allow::Literal => false,
    }
}

fn denied_by(model: &str, settings: &Settings) -> bool {
    let entries = settings.denies();
    if entries.is_empty() {
        return false;
    }
    let typed = strip_tags(model.trim());
    let resolved = strip_tags(resolve(&typed).trim());
    let mut names = vec![typed.to_lowercase()];
    if !names.contains(&resolved.to_lowercase()) {
        names.push(resolved.to_lowercase());
    }
    let maps = settings.deny_maps();
    let combined: Map<String, Value> = maps.iter().flat_map(|map| map.clone()).collect();
    for map in &maps {
        for (name, target) in map {
            let Some(target) = target.as_str() else { continue };
            if parse_id(target).is_none() && names.iter().any(|known| same(target, known)) {
                let name = strip_1m(&lower(name)).to_string();
                if !names.contains(&name) {
                    names.push(name);
                }
            }
        }
    }
    let hit = |name: &str, id: Option<&ModelId>| entries.iter().any(|entry| deny_matches(entry, name, id));
    let through = |spelling: &str, name: &str| {
        hit(name, spelled_id(spelling, None).as_ref()) || hit(name, spelled_id(spelling, Some(&combined)).as_ref())
    };
    for name in &names {
        let denied = match parse_id(name) {
            Some(id) => hit(name, Some(&id)),
            None => hit(name, None) || through(name, name),
        };
        if denied {
            return true;
        }
    }
    let mut spellings = vec![typed.clone()];
    if resolved != typed {
        spellings.push(resolved);
    }
    spellings.iter().any(|spelling| {
        let name = spelling.to_lowercase();
        parse_id(&name).is_none() && through(spelling, &name)
    })
}

fn redirect(model: &str, env_free: bool) -> Option<String> {
    if is_alias(model) {
        return None;
    }
    let target = if env_free { builtin(model)? } else { lower(&resolve(model)) };
    let target = strip_1m(&target).to_string();
    (target != model).then_some(target)
}

fn alias_holds(model: &str, check: &Check, settings: &Settings) -> bool {
    let resolved = strip_1m(&lower(&resolve(model))).to_string();
    if builtin(model).is_some_and(|target| strip_1m(&target) == resolved) {
        return true;
    }
    if is_alias(&resolved) {
        return false;
    }
    allowed_by(&resolved, &Check { env_free: true, ..*check }, settings)
}

fn in_family(model: &str, family: &str, env_free: bool) -> bool {
    if !is_alias(model) {
        return has_word(model, family);
    }
    if env_free {
        return builtin(model).is_some_and(|target| has_word(&target, family));
    }
    has_word(&lower(&resolve(model)), family)
}

fn by_prefix(model: &str, entry: &str) -> bool {
    let name = if is_alias(model) { strip_1m(&lower(&resolve(model))).to_string() } else { model.to_string() };
    extends(&name, entry) || !entry.starts_with("claude-") && extends(&name, &format!("claude-{entry}"))
}

fn exact_version(model: &str, entry: &str, env_free: bool) -> bool {
    match allow_entry(entry) {
        Allow::Family(_) => true,
        Allow::Model { id: allowed, latest } => {
            let name = if !is_alias(model) {
                model.to_string()
            } else if env_free {
                builtin(model).unwrap_or_else(|| model.to_string())
            } else {
                strip_1m(&lower(&resolve(model))).to_string()
            };
            parse_id(&name).is_some_and(|id| {
                allowed.family == id.family
                    && allowed.legacy_order == id.legacy_order
                    && allowed.major == id.major
                    && allowed.minor.unwrap_or(0) == id.minor.unwrap_or(0)
                    && allowed.trailer == id.trailer
                    && (!is_latest(&name, &id) || latest)
            })
        }
        _ => false,
    }
}

fn allowed_by(model: &str, check: &Check, settings: &Settings) -> bool {
    if denied_by(model, settings) {
        return false;
    }
    if check.allowlist.is_none() {
        if crate::managed_settings::models_held_closed() {
            return false;
        }
        if !check.skip_entitlements && refused_entitlement(model, settings) {
            return false;
        }
    }
    let list: Vec<String> = match (check.allowlist, &settings.available) {
        (Some(list), _) => list.to_vec(),
        (None, Some(list)) => list.clone(),
        (None, None) => return true,
    };
    if list.is_empty() {
        return false;
    }
    let exact = settings.exact();
    let list: Vec<String> = list
        .iter()
        .filter(|entry| !exact || !matches!(allow_entry(entry), Allow::Ignored))
        .map(|entry| strip_1m(&lower(entry)).to_string())
        .collect();
    if list.is_empty() {
        return false;
    }
    let typed = strip_1m(&lower(model)).to_string();
    if exact {
        if let Some(target) = redirect(&typed, check.env_free) {
            if redirect(&target, check.env_free).is_some() || !allowed_by(&target, check, settings) {
                return false;
            }
        }
    }
    if list.contains(&typed) && !is_family(&typed) && (check.env_free || !is_alias(&typed) || alias_holds(&typed, check, settings)) {
        return true;
    }
    let named = if let Some(map) = check.overrides {
        unmap(model, map)
    } else if check.ignore_overrides {
        model.to_string()
    } else if settings.policy.contains_key("availableModels") {
        unmap(model, &settings.listed_overrides())
    } else {
        unmap(model, &settings.overrides)
    };
    let named = strip_1m(&lower(&named)).to_string();
    if list.contains(&named)
        && (!is_family(&named) || !narrowed(&named, &list))
        && (check.env_free || named != typed || !is_alias(&named) || alias_holds(&named, check, settings))
    {
        return true;
    }
    if list.iter().any(|entry| is_family(entry) && !narrowed(entry, &list) && in_family(&named, entry, check.env_free)) {
        return true;
    }
    if is_alias(&named) && list.contains(&strip_1m(&lower(&resolve(&named))).to_string()) {
        return true;
    }
    if list.iter().any(|entry| !is_family(entry) && is_alias(entry) && builtin(entry).is_some_and(|target| strip_1m(&target) == named)) {
        return true;
    }
    list.iter().any(|entry| {
        !is_family(entry) && !is_alias(entry) && by_prefix(&named, entry) && (!exact || exact_version(&named, entry, check.env_free))
    })
}

pub fn allowed(model: &str) -> bool {
    allowed_by(model, &Check::default(), &Settings::load())
}

pub fn allowed_ignoring_overrides(model: &str) -> bool {
    allowed_by(model, &Check { ignore_overrides: true, ..Check::default() }, &Settings::load())
}

pub fn env_default() -> Option<String> {
    let named = crate::env_registry::env_str("ANTHROPIC_DEFAULT_MODEL")?;
    let typed = lower(&named);
    let typed = typed.trim();
    if matches!(typed, "default" | "inherit") || strip_1m(typed) == "haiku" || pair(strip_1m(typed)).is_some() {
        return None;
    }
    let settings = Settings::load();
    let enforce_set = crate::config::setting_by_source("enforceAvailableModels").last().is_some_and(|(_, value)| *value == Value::Bool(true));
    if settings.enforced().is_some() || enforce_set {
        return None;
    }
    if !allowed_by(&named, &Check::default(), &settings) || served_refusal(&named).is_some() {
        return None;
    }
    Some(named)
}

fn enforced_by(model: &str, settings: &Settings) -> Option<bool> {
    let (list, overrides) = settings.enforced()?;
    let check = Check { allowlist: Some(&list), overrides: Some(&overrides), env_free: true, ..Check::default() };
    if !allowed_by(model, &check, settings) {
        return Some(false);
    }
    let name = strip_1m(&lower(model)).trim().to_string();
    let legacy = serves_catalog() && LEGACY.contains(&name.as_str());
    Some(!(is_alias(&name) || legacy) || alias_holds(&name, &check, settings))
}

pub fn permitted(model: &str) -> bool {
    let settings = Settings::load();
    enforced_by(model, &settings).unwrap_or_else(|| allowed_by(model, &Check::default(), &settings))
}

pub fn denied(model: &str) -> bool {
    denied_by(model, &Settings::load())
}

pub(crate) fn override_maps() -> Vec<Map<String, Value>> {
    Settings::load().entitlement_maps().cloned().collect()
}

pub fn restricted() -> bool {
    let settings = Settings::load();
    settings.available.is_some() || !settings.unentitled.is_empty() || !settings.denies().is_empty()
}

pub fn entitlement_refused(model: &str) -> bool {
    refused_entitlement(model, &Settings::load())
}

pub fn allowed_skipping_entitlements(model: &str) -> bool {
    allowed_by(model, &Check { skip_entitlements: true, ..Check::default() }, &Settings::load())
}

pub fn resolved_id(model: &str) -> String {
    strip_1m(&resolve(model)).to_string()
}

pub fn access_row_entitles(model: &str, team: bool) -> bool {
    let rows = access_rows();
    if rows.is_empty() {
        return team;
    }
    let key = entitlement_key(model);
    rows.iter().any(|(name, entitled)| *entitled && entitlement_key(name) == key)
}

pub fn newest_allowed(family: &str) -> Option<String> {
    newest_in(family, &Settings::load(), super::unknown::retired)
}

fn newest_in(family: &str, settings: &Settings, retired: impl Fn(&str) -> bool) -> Option<String> {
    for id in super::MODEL_CATALOG.iter().rev().map(|row| row.id).filter(|id| has_word(id, family)) {
        if retired(id) {
            return None;
        }
        if allowed_by(id, &Check::default(), settings) && !(serves_catalog() && LEGACY.contains(&id)) {
            return Some(id.to_string());
        }
    }
    None
}

pub(super) fn takes_1m_suffix(model: &str) -> bool {
    super::info(model).map(|row| row.context_window < 1_000_000).unwrap_or(true)
}

pub(super) fn one_m_enabled() -> bool {
    crate::config::env_flag("CLAUDE_CODE_DISABLE_1M_CONTEXT") != Some(true)
}

pub fn step_down(model: &str) -> Option<String> {
    let typed = lower(model);
    let family = strip_1m(&typed).trim().to_string();
    if !is_family(&family) || !serves_catalog() {
        return None;
    }
    let settings = Settings::load();
    if settings.available.is_none() && settings.unentitled.is_empty() && settings.denies().is_empty() {
        return None;
    }
    let newest = newest_allowed(&family)?;
    if !enforced_by(&newest, &settings).unwrap_or_else(|| allowed_by(&newest, &Check::default(), &settings)) || refused_entitlement(&newest, &settings) {
        return None;
    }
    if family == typed {
        return Some(newest);
    }
    let wide = match family.as_str() {
        "opus" | "sonnet" => one_m_enabled(),
        _ => true,
    };
    Some(if wide && takes_1m_suffix(&newest) { format!("{newest}[1m]") } else { newest })
}

fn unlisted(model: &str, settings: &Settings) -> bool {
    if !settings.exact() {
        return false;
    }
    let Some(list) = settings.policy.get("availableModels").map(strings) else { return false };
    if list.iter().all(|entry| matches!(allow_entry(entry), Allow::Ignored)) {
        return false;
    }
    !allowed_by(model, &Check { allowlist: Some(&list), ..Check::default() }, settings)
}

fn blocked(model: &str, settings: &Settings) -> bool {
    denied_by(model, settings) || unlisted(model, settings)
}

fn first_listed(settings: &Settings) -> Option<String> {
    let list = settings.policy.get("availableModels").map(strings).unwrap_or_default();
    let exact = settings.exact();
    for entry in list {
        let name = strip_1m(&lower(&entry)).to_string();
        if name.is_empty() {
            continue;
        }
        let bare = name.strip_prefix("claude-").unwrap_or(&name);
        let family = if is_family(&name) { Some(name.as_str()) } else if exact && is_family(bare) { Some(bare) } else { None };
        if let Some(family) = family {
            if let Some(model) = newest_allowed(family) {
                return Some(model);
            }
            continue;
        }
        if is_alias(&name) || name == "default" {
            continue;
        }
        let id = if parse_id(&name).is_some() {
            name
        } else if parse_id(&format!("claude-{name}")).is_some() {
            format!("claude-{name}")
        } else {
            entry.trim().to_string()
        };
        if allowed_by(&id, &Check::default(), settings) {
            return Some(id);
        }
    }
    None
}

fn unblocked_default(model: &str, settings: &Settings) -> Option<String> {
    let blocked = blocked(model, settings);
    if !blocked && !refused_entitlement(model, settings) {
        return None;
    }
    let order = ["opus", "sonnet", "haiku"];
    let id = super::canonical(&resolve(model));
    let start = order.iter().position(|family| id.contains(family)).unwrap_or(0);
    for family in &order[start..] {
        let candidate = super::family_default(family);
        if allowed_by(&candidate, &Check::default(), settings) {
            return Some(candidate);
        }
        if let Some(newest) = newest_allowed(family) {
            return Some(newest);
        }
    }
    if !blocked {
        return None;
    }
    first_listed(settings)
}

fn enforced_default(model: &str, settings: &Settings) -> Option<String> {
    let (list, overrides) = settings.enforced()?;
    let check = Check { allowlist: Some(&list), overrides: Some(&overrides), env_free: true, ..Check::default() };
    if allowed_by(model, &check, settings) {
        return None;
    }
    let mapped = |candidate: String| {
        overrides
            .iter()
            .find(|(name, _)| same(name, &candidate))
            .and_then(|(_, target)| target.as_str().map(|target| target.trim().to_string()))
            .filter(|target| !target.is_empty())
            .unwrap_or(candidate)
    };
    for entry in &list {
        let entry = entry.trim();
        if entry.is_empty() {
            continue;
        }
        let name = entry.to_lowercase();
        let candidate = match builtin(strip_1m(&name)) {
            Some(target) if is_alias(strip_1m(&name)) => target,
            _ => resolve(if name.starts_with("claude-") || parse_id(&format!("claude-{name}")).is_none() { entry } else { &name }),
        };
        let candidate = if parse_id(&candidate).is_none() && !candidate.starts_with("claude-") && parse_id(&format!("claude-{candidate}")).is_some() {
            format!("claude-{candidate}")
        } else {
            candidate
        };
        if allowed_by(&candidate, &check, settings) {
            return Some(mapped(candidate));
        }
    }
    None
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum DefaultSource {
    Org,
    Enforced,
    Entitlement,
    ManagedDeny,
    Env,
    Tier,
}

fn org_pick(name: &str, settings: &Settings) -> Option<String> {
    let picked = enforced_default(name, settings).unwrap_or_else(|| name.to_string());
    let picked = unblocked_default(&picked, settings).unwrap_or(picked);
    if served_refusal(&picked).is_some() {
        return None;
    }
    Some(if takes_alias(&picked) { resolve(&picked) } else { picked })
}

static ORG_DEFAULT: Mutex<Option<String>> = Mutex::new(None);

fn overrides_saved_model(source: &str, override_user_selection: bool) -> bool {
    override_user_selection && matches!(source, "userSettings" | "projectSettings" | "localSettings")
}

pub(crate) fn use_org_instead_of_saved(sources: &[(String, Value)]) -> bool {
    let Some((source, _)) = sources.iter().rev().find(|(_, doc)| doc.get("model").is_some()) else { return false };
    org_cache().is_some_and(|(_, overrides)| overrides_saved_model(source, overrides))
}

fn org_default_setting(settings: &Settings) -> Option<String> {
    if let Some(held) = ORG_DEFAULT.lock().clone() {
        return Some(held);
    }
    let (name, _) = org_cache()?;
    if !recognized(&name) {
        static WARNED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
        if !WARNED.swap(true, std::sync::atomic::Ordering::Relaxed) {
            crate::skills::debug_log_at("WARN", &format!("Org default model \"{name}\" is not one this build recognizes; using the standard default instead"));
        }
        return None;
    }
    let model = org_pick(&name, settings)?;
    *ORG_DEFAULT.lock() = Some(model.clone());
    Some(model)
}

pub fn default_setting(tier: String) -> (String, DefaultSource) {
    let settings = Settings::load();
    if let Some(org) = org_default_setting(&settings) {
        return (org, DefaultSource::Org);
    }
    if let Some(env) = env_default() {
        return (env, DefaultSource::Env);
    }
    let enforced = enforced_default(&tier, &settings);
    let base = enforced.as_deref().unwrap_or(&tier);
    let fallback = unblocked_default(base, &settings);
    match (enforced, fallback) {
        (Some(pick), fallback) => (fallback.unwrap_or(pick), DefaultSource::Enforced),
        (None, Some(fallback)) => {
            let source = if refused_entitlement(&tier, &settings) { DefaultSource::Entitlement } else { DefaultSource::ManagedDeny };
            (fallback, source)
        }
        (None, None) => (tier, DefaultSource::Tier),
    }
}

pub fn default_for(tier: String) -> String {
    default_setting(tier).0
}

pub fn tier_restricted(tier: &str) -> bool {
    let settings = Settings::load();
    enforced_default(tier, &settings).is_some() || unblocked_default(tier, &settings).is_some()
}

pub fn source_suffix(source: DefaultSource) -> &'static str {
    match source {
        DefaultSource::Org => " \u{b7} Org default",
        DefaultSource::Enforced | DefaultSource::Entitlement | DefaultSource::ManagedDeny => " \u{b7} Set by your organization",
        DefaultSource::Env => {
            let named = env_default();
            let by_policy = crate::config::setting_by_source("env").into_iter().any(|(name, env)| {
                name == "policySettings" && env.get("ANTHROPIC_DEFAULT_MODEL").and_then(Value::as_str) == named.as_deref()
            });
            if by_policy { " \u{b7} Set by your organization" } else { " \u{b7} Set by ANTHROPIC_DEFAULT_MODEL" }
        }
        DefaultSource::Tier => "",
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Moment {
    Start,
    Switch,
}

pub fn shown(model: &str) -> String {
    let kept: String = model.chars().filter(|c| c.is_ascii_alphanumeric() || "._:/@[]-".contains(*c)).collect();
    if kept.is_empty() {
        return "(unrecognized model name)".into();
    }
    if kept.chars().count() > 128 {
        return format!("{}\u{2026}", kept.chars().take(128).collect::<String>());
    }
    kept
}

pub fn default_refusal(model: &str, moment: Moment) -> Option<String> {
    let settings = Settings::load();
    let denied = denied_by(model, &settings);
    let name = shown(strip_1m(model));
    if !denied && unlisted(model, &settings) {
        let lead = if moment == Moment::Start { "MikMik can't start" } else { "Can't switch to the default model" };
        return Some(format!(
            "{lead}: your organization allows only the models listed in \"availableModels\", and none of them can be used as the default model ({name} isn't listed). Ask your administrator to update \"availableModels\"."
        ));
    }
    if !denied {
        return None;
    }
    let lead = if moment == Moment::Start {
        format!("MikMik can't start: your organization's managed settings block the default model ({name}) in \"deniedModels\"")
    } else {
        format!("Can't switch to the default model: your organization's managed settings block it ({name}) in \"deniedModels\"")
    };
    Some(format!("{lead}, and none of the models they allow can be used as the default instead. Ask your administrator to update \"deniedModels\" or \"availableModels\"."))
}

pub fn restricted_text(requested: &str, using: &str) -> String {
    format!("Model \"{}\" is restricted by your organization's settings. Using {} instead.", shown(requested), shown(using))
}

pub struct Pick {
    pub model: Option<String>,
    pub substituted_from: Option<String>,
}

fn takes_alias(name: &str) -> bool {
    let name = lower(name);
    is_alias(&name) || strip_1m(&name) != name && is_alias(strip_1m(&name))
}

fn carriers(name: &str) -> Vec<String> {
    let resolved = resolve(name);
    match pair(strip_1m(&lower(name))) {
        Some(pair) => vec![super::family_default(pair.plan), resolved],
        None => vec![resolved],
    }
}

fn no_1m_window(model: &str) -> bool {
    let id = super::canonical(model);
    id.contains("claude-3-") || ["claude-opus-4-0", "claude-opus-4-1", "claude-opus-4-5", "claude-haiku-4-5"].contains(&id.as_str())
}

fn native_row(spelling: &str) -> bool {
    let id = super::canonical(&unmap(spelling.trim(), &Settings::load().overrides));
    !is_alias(&id) && super::info(&id).is_some_and(|row| row.context_window >= 1_000_000)
}

pub(crate) fn native_1m(model: &str) -> bool {
    if !one_m_enabled() {
        return false;
    }
    let base = strip_1m(model);
    native_row(base) || base != model && native_row(model)
}

fn extra_usage_allows_1m() -> bool {
    match crate::config::read_global_root().get("cachedExtraUsageDisabledReason") {
        None => false,
        Some(Value::Null) => true,
        Some(reason) => reason.as_str() == Some("out_of_credits"),
    }
}

pub(crate) fn one_m_billable() -> bool {
    if !one_m_enabled() {
        return false;
    }
    let subscriber_api = crate::tools::remote_trigger::claude_ai_subscriber()
        && (crate::runtime_env::var_os("ANTHROPIC_UNIX_SOCKET").is_some_and(|value| !value.is_empty()) || first_party_host());
    !subscriber_api || extra_usage_allows_1m()
}

pub fn room_window_cap() -> Option<u64> {
    let subscriber_api = crate::tools::remote_trigger::claude_ai_subscriber()
        && (crate::runtime_env::var_os("ANTHROPIC_UNIX_SOCKET").is_some_and(|value| !value.is_empty()) || first_party_host());
    let usage_based_seat = crate::usage_credits::plan().as_deref() == Some("enterprise")
        && crate::config::global_oauth_account()
            .and_then(|account| account.get("seatTier").and_then(Value::as_str).map(str::to_string))
            .as_deref()
            == Some("enterprise_usage_based");
    let zero_tier = crate::oauth::load().and_then(|stored| stored.rate_limit_tier).as_deref() == Some("default_claude_zero");
    let reason_is_none = matches!(crate::config::read_global_root().get("cachedExtraUsageDisabledReason"), Some(Value::Null));
    (subscriber_api && !usage_based_seat && !zero_tier && !reason_is_none).then_some(200_000)
}

fn opus_1m_served() -> bool {
    if !one_m_enabled() || !matches!(super::provider(), super::Provider::FirstParty) {
        return false;
    }
    let subscriber = crate::tools::remote_trigger::claude_ai_subscriber();
    let plan = subscriber.then(crate::usage_credits::plan).flatten();
    if plan.as_deref() == Some("pro") || subscriber && plan.is_none() {
        return false;
    }
    if crate::runtime_env::var_os("ANTHROPIC_DEFAULT_OPUS_MODEL").is_none() {
        let opus = super::family_default("opus");
        if no_1m_window(&opus) && !native_1m(&opus) {
            return false;
        }
    }
    true
}

fn desktop_print() -> bool {
    let flag = |name: &str| crate::config::env_flag(name) == Some(true);
    !crate::transcript::interactive()
        && matches!(crate::runtime_env::var("CLAUDE_CODE_ENTRYPOINT").as_deref(), Ok("claude-desktop" | "claude-desktop-3p" | "local-agent"))
        && !flag("CLAUDE_CODE_CHILD_SESSION")
        && !flag("CLAUDECODE")
}

pub fn slash(command: &str) -> Option<String> {
    (!desktop_print()).then(|| format!("/{command}"))
}

fn first_party_host() -> bool {
    crate::runtime_env::var_os("_CLAUDE_CODE_ASSUME_FIRST_PARTY_BASE_URL").is_some_and(|value| !value.is_empty()) || crate::cloud::first_party_base_url()
}

fn one_m_refusal(name: &str) -> Option<String> {
    let typed = lower(name);
    let base = strip_1m(&typed).to_string();
    if base == typed || !takes_alias(&typed) {
        return None;
    }
    let command = slash("model");
    if !one_m_enabled() {
        return Some(match &command {
            Some(run) => format!("1M context is turned off here (CLAUDE_CODE_DISABLE_1M_CONTEXT is set), so '{name}' isn't available. Run {run} {base} instead."),
            None => format!("1M context is turned off (CLAUDE_CODE_DISABLE_1M_CONTEXT is set), so '{name}' isn\u{2019}t available. Switch to {base} instead."),
        });
    }
    if let Some(carrier) = carriers(&typed).iter().find(|model| no_1m_window(model)) {
        let carrier = strip_1m(carrier);
        let shown = super::display(carrier).unwrap_or_else(|| carrier.to_string());
        return Some(match &command {
            Some(run) => format!("{shown} doesn't have a 1M context window, so '{name}' isn't available. Run {run} {base} to use it with its standard context window."),
            None => format!("{shown} doesn\u{2019}t have a 1M context window, so '{name}' isn\u{2019}t available. Switch to {base} to use its standard context window."),
        });
    }
    if base == "haiku" {
        return Some(match &command {
            Some(run) => format!("'{name}' isn't available: the {base} setting switches models in plan mode and has no 1M form. Run {run} {base}, or {run} sonnet[1m] for a 1M context window."),
            None => format!("'{name}' isn\u{2019}t available, because the {base} setting switches models in plan mode and has no 1M form. You can switch to {base}, or to sonnet[1m] for a 1M context window."),
        });
    }
    None
}

const ONE_M_DOCS: &str = "Learn more: https://code.claude.com/docs/en/model-config#extended-context-with-1m";

fn runs_family(typed: &str, family: &str) -> bool {
    typed.contains(family) || pair(strip_1m(typed.trim())).is_some_and(|pair| pair.uses(family))
}

fn one_m_unbillable(name: &str) -> Option<String> {
    let typed = lower(name);
    if !typed.contains("[1m]") || one_m_billable() {
        return None;
    }
    if runs_family(&typed, "opus") && !carriers(name).iter().all(|model| native_1m(model)) && !opus_1m_served() {
        return Some(format!("Opus with 1M context is not available for your account. {ONE_M_DOCS}"));
    }
    let legacy = ["claude-sonnet-4-5", "claude-sonnet-4-0", "claude-3-7-sonnet", "claude-3-5-sonnet"].contains(&super::canonical(typed.trim()).as_str());
    if runs_family(&typed, "sonnet") && !legacy && !native_1m(&resolve(name)) {
        return Some(format!("Sonnet with 1M context is not available for your account. {ONE_M_DOCS}"));
    }
    None
}

struct ModelOption {
    value: Option<String>,
    label: String,
    description: String,
    disabled: bool,
}

fn server_text(text: &str, drop: &[char], limit: usize) -> String {
    let kept: String = text.chars().filter(|ch| !ch.is_control() && !drop.contains(ch)).collect();
    let spaced = kept.replace("](", "] (").replace("![", "! [").replace("][", "] [").replace("]:", "] :");
    spaced.chars().take(limit).collect::<String>().trim().to_string()
}

pub(crate) fn server_description(text: &str) -> String {
    let spaced = server_text(text, &[], usize::MAX).replace('<', "< ");
    let collapsed = spaced.split_whitespace().collect::<Vec<_>>().join(" ");
    collapsed.chars().take(2048).collect::<String>().trim().to_string()
}

const KX_LIMIT: usize = 255;

pub fn label(text: &str) -> String {
    server_text(text, &['`', '<', '>'], KX_LIMIT)
}

fn model_options() -> Vec<ModelOption> {
    let root = crate::config::read_global_root();
    let rows = root.get("additionalModelOptionsCache").and_then(Value::as_array).cloned().unwrap_or_default();
    rows.iter()
        .filter(|row| matches!(row.get("value"), Some(Value::String(_) | Value::Null)))
        .filter_map(|row| {
            let value = row.get("value").and_then(Value::as_str).map(str::to_string);
            let label = server_text(row.get("label")?.as_str()?, &['`', '<', '>'], KX_LIMIT);
            let label = if label.is_empty() { value.as_deref().map(|value| server_text(value, &['`', '<', '>'], KX_LIMIT)).unwrap_or_default() } else { label };
            Some(ModelOption {
                value,
                label,
                description: server_description(row.get("description")?.as_str()?),
                disabled: row.get("disabled") == Some(&Value::Bool(true)),
            })
        })
        .collect()
}

pub(crate) fn option_labels() -> Vec<(String, String)> {
    model_options().into_iter().filter_map(|row| Some((row.value?, row.label))).collect()
}

pub struct OfferedRow {
    pub value: String,
    pub label: String,
    pub description: String,
    pub disabled: bool,
}

pub fn offered_rows() -> Vec<OfferedRow> {
    if !matches!(super::provider(), super::Provider::FirstParty) {
        return Vec::new();
    }
    let own_host = first_party_host();
    model_options()
        .into_iter()
        .filter(|row| own_host || !row.disabled)
        .filter_map(|row| Some(OfferedRow { value: row.value?, label: row.label, description: row.description, disabled: row.disabled }))
        .collect()
}

enum Served {
    Disabled(String),
    Absent(String),
}

fn catalog_family(model: &str) -> Option<&'static str> {
    super::info(model).map(|row| row.family)
}

fn options_enable(family: &str, target: Option<&str>, options: &[ModelOption]) -> bool {
    let rows: Vec<(String, bool)> = options
        .iter()
        .filter_map(|row| row.value.as_deref().map(|value| (super::canonical(value), !row.disabled)))
        .filter(|(id, _)| id.contains(&format!("claude-{family}-")))
        .collect();
    let named: Vec<&(String, bool)> = rows.iter().filter(|(id, _)| Some(id.as_str()) == target).collect();
    if named.is_empty() { rows.iter().any(|(_, enabled)| *enabled) } else { named.iter().any(|(_, enabled)| *enabled) }
}

pub fn served_disabled(model: &str) -> Option<String> {
    match served_refusal(model)? {
        Served::Disabled(description) => Some(description),
        Served::Absent(_) => None,
    }
}

pub fn served_refused(model: &str) -> bool {
    served_refusal(model).is_some()
}

fn served_refusal(model: &str) -> Option<Served> {
    let target = if takes_alias(model) { resolve(model) } else { model.to_string() };
    let key = |name: &str| super::canonical(strip_1m(&lower(name)).trim());
    let (typed, named) = (key(model), key(&target));
    if let Some(catalog) = super::served::catalog() {
        if !named_outside_catalog([model, &target], &super::gateway_discovery::rows(), &setting_models()) {
            if let Some(reason) = super::served::catalog_refusal(&catalog, model, &target, [&typed, &named]) {
                return Some(Served::Disabled(reason));
            }
        }
    }
    if !matches!(super::provider(), super::Provider::FirstParty) || !first_party_host() {
        return None;
    }
    let options = model_options();
    let names = |row: &&ModelOption| row.value.as_deref().is_some_and(|value| key(value) == typed || key(value) == named);
    if let Some(row) = options.iter().filter(|row| row.disabled).find(names) {
        return Some(Served::Disabled(row.description.clone()));
    }
    let id = super::canonical(&target);
    let offered = options.iter().filter(|row| !row.disabled).any(|row| names(&row));
    let shown = || super::display(&target).unwrap_or_else(|| "That model".to_string());
    if !offered && catalog_family(&id) == Some("fable") {
        let fable = super::canonical(&super::family_default("fable"));
        let any_fable = options.iter().any(|row| row.value.as_deref().is_some_and(|value| super::canonical(value).contains("claude-fable-")));
        if any_fable && !options_enable("fable", Some(&fable), &options) {
            return Some(Served::Absent(shown()));
        }
    }
    if !offered && catalog_family(&id) == Some("mythos") && !options_enable("mythos", Some(&id), &options) {
        return Some(Served::Absent(shown()));
    }
    None
}

fn setting_models() -> Vec<String> {
    if matches!(super::provider(), super::Provider::FirstParty) && first_party_host() {
        return Vec::new();
    }
    let mut models: Vec<String> = ["ANTHROPIC_DEFAULT_FABLE_MODEL", "ANTHROPIC_DEFAULT_OPUS_MODEL", "ANTHROPIC_DEFAULT_SONNET_MODEL", "ANTHROPIC_DEFAULT_HAIKU_MODEL", "ANTHROPIC_CUSTOM_MODEL_OPTION"]
        .iter()
        .filter_map(|name| crate::runtime_env::var(name).ok())
        .collect();
    if matches!(super::provider(), super::Provider::Mantle | super::Provider::Foundry) {
        let provider = crate::model_catalog::catalog_provider(crate::tips::provider());
        models.extend(["opus", "sonnet", "haiku"].iter().filter_map(|family| crate::model_catalog::alias_default(family, provider)).map(str::to_string));
    }
    models
}

fn named_outside_catalog(spellings: [&str; 2], gateway: &[super::PickerRow], settings: &[String]) -> bool {
    let identity = |name: &str| super::canonical(strip_1m(&lower(name)));
    let wanted = spellings.map(identity);
    let names = |value: &str| spellings.iter().any(|spelling| same(value, spelling)) || wanted.contains(&identity(value));
    gateway.iter().any(|row| !row.disabled && names(&row.value)) || settings.iter().any(|value| names(value))
}

#[derive(Default)]
struct Probe {
    valid: bool,
    error: String,
    not_found: bool,
    permission_denied: bool,
}

impl Probe {
    fn valid() -> Probe {
        Probe { valid: true, ..Probe::default() }
    }

    fn invalid(error: String) -> Probe {
        Probe { error, ..Probe::default() }
    }
}

static VALIDATED: Mutex<Vec<String>> = Mutex::new(Vec::new());

const FALLBACKS_3P: [(&str, &str, &str); 16] = [
    ("fable-5-2", "claude-fable-5-1", "fable"),
    ("fable-5-1", "claude-fable-5", "fable"),
    ("fable-5", "claude-opus-5-5", "fable"),
    ("opus-5-6", "claude-opus-5-5", "opus"),
    ("opus-5-5", "claude-opus-5", "opus"),
    ("opus-5", "claude-opus-4-8", "opus"),
    ("opus-4-8", "claude-opus-4-7", "opus"),
    ("opus-4-7", "claude-opus-4-6", "opus"),
    ("opus-4-6", "claude-opus-4-5", "opus"),
    ("opus-4-5", "claude-opus-4-1", "opus"),
    ("sonnet-5-6", "claude-sonnet-5-5", "sonnet"),
    ("sonnet-5-5", "claude-sonnet-5", "sonnet"),
    ("sonnet-5", "claude-sonnet-4-6", "sonnet"),
    ("sonnet-4-6", "claude-sonnet-4-5", "sonnet"),
    ("sonnet-4-5", "claude-sonnet-4-0", "sonnet"),
    ("haiku-5-5", "claude-haiku-4-5", "haiku"),
];

const PROVIDER_IDS: [(&str, &str, &str, &str, &str, Option<&str>); 17] = [
    ("claude-fable-5-2", "claude-fable-5-2", "us.anthropic.claude-fable-5-2", "claude-fable-5-2", "claude-fable-5-2", Some("anthropic.claude-fable-5-2")),
    ("claude-fable-5-1", "claude-fable-5-1", "us.anthropic.claude-fable-5-1", "claude-fable-5-1", "claude-fable-5-1", Some("anthropic.claude-fable-5-1")),
    ("claude-fable-5", "claude-fable-5", "us.anthropic.claude-fable-5", "claude-fable-5", "claude-fable-5", Some("anthropic.claude-fable-5")),
    ("claude-opus-5-6", "claude-opus-5-6", "us.anthropic.claude-opus-5-6", "claude-opus-5-6", "claude-opus-5-6", None),
    ("claude-opus-5-5", "claude-opus-5-5", "us.anthropic.claude-opus-5-5", "claude-opus-5-5", "claude-opus-5-5", Some("anthropic.claude-opus-5-5")),
    ("claude-opus-5", "claude-opus-5", "us.anthropic.claude-opus-5", "claude-opus-5", "claude-opus-5", Some("anthropic.claude-opus-5")),
    ("claude-opus-4-8", "claude-opus-4-8", "us.anthropic.claude-opus-4-8", "claude-opus-4-8", "claude-opus-4-8", Some("anthropic.claude-opus-4-8")),
    ("claude-opus-4-7", "claude-opus-4-7", "us.anthropic.claude-opus-4-7", "claude-opus-4-7", "claude-opus-4-7", Some("anthropic.claude-opus-4-7")),
    ("claude-opus-4-6", "claude-opus-4-6", "us.anthropic.claude-opus-4-6-v1", "claude-opus-4-6", "claude-opus-4-6", None),
    ("claude-opus-4-5", "claude-opus-4-5-20251101", "us.anthropic.claude-opus-4-5-20251101-v1:0", "claude-opus-4-5@20251101", "claude-opus-4-5", None),
    ("claude-opus-4-1", "claude-opus-4-1-20250805", "us.anthropic.claude-opus-4-1-20250805-v1:0", "claude-opus-4-1@20250805", "claude-opus-4-1", None),
    ("claude-sonnet-5-6", "claude-sonnet-5-6", "us.anthropic.claude-sonnet-5-6", "claude-sonnet-5-6", "claude-sonnet-5-6", None),
    ("claude-sonnet-5-5", "claude-sonnet-5-5", "us.anthropic.claude-sonnet-5-5", "claude-sonnet-5-5", "claude-sonnet-5-5", Some("anthropic.claude-sonnet-5-5")),
    ("claude-sonnet-5", "claude-sonnet-5", "us.anthropic.claude-sonnet-5", "claude-sonnet-5", "claude-sonnet-5", Some("anthropic.claude-sonnet-5")),
    ("claude-sonnet-4-6", "claude-sonnet-4-6", "us.anthropic.claude-sonnet-4-6", "claude-sonnet-4-6", "claude-sonnet-4-6", None),
    ("claude-sonnet-4-5", "claude-sonnet-4-5-20250929", "us.anthropic.claude-sonnet-4-5-20250929-v1:0", "claude-sonnet-4-5@20250929", "claude-sonnet-4-5", None),
    ("claude-sonnet-4-0", "claude-sonnet-4-20250514", "us.anthropic.claude-sonnet-4-20250514-v1:0", "claude-sonnet-4@20250514", "claude-sonnet-4", None),
];

const MANTLE_STAND_IN: &str = "anthropic.claude-haiku-4-5";

fn provider_model_id(model: &str) -> Option<String> {
    let &(_, first_party, bedrock, vertex, foundry, mantle) = PROVIDER_IDS.iter().find(|row| row.0 == model)?;
    let overrides = Settings::load().overrides;
    if let Some(target) = overrides.get(first_party).and_then(Value::as_str).filter(|target| !target.is_empty()) {
        return Some(target.to_string());
    }
    Some(match super::provider() {
        super::Provider::Bedrock => {
            let region = ["AWS_REGION", "AWS_DEFAULT_REGION"]
                .iter()
                .find_map(|name| crate::runtime_env::var(name).ok().filter(|value| !value.trim().is_empty()))
                .or_else(crate::onboarding::provider::shared_config_region)
                .unwrap_or_else(|| "us-east-1".into());
            let prefix = if region.starts_with("us-gov-") {
                "us-gov".to_string()
            } else if let Some(prefix) = crate::runtime_env::var("ANTHROPIC_BEDROCK_REGION_PREFIX").ok() {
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
            let rest = bedrock.split_once('.').map_or(bedrock, |(_, rest)| rest);
            format!("{prefix}.{rest}")
        }
        super::Provider::Vertex => vertex.to_string(),
        super::Provider::Foundry => foundry.to_string(),
        super::Provider::Mantle => mantle.unwrap_or(MANTLE_STAND_IN).to_string(),
        _ => first_party.to_string(),
    })
}
pub(crate) fn classifier_provider_id(model: &str) -> Option<String> {
    provider_model_id(model)
}

pub(crate) fn classifier_overrides() -> Map<String, Value> {
    Settings::load().overrides
}

fn third_party_fallback(model: &str) -> Option<String> {
    if serves_catalog() {
        return None;
    }
    let lowered = model.to_lowercase();
    let &(_, fallback, family) = FALLBACKS_3P.iter().find(|(needle, _, _)| lowered.contains(needle) || lowered.contains(&needle.replace('-', "_")))?;
    if family == "fable" && fallback.starts_with("claude-opus-") {
        if let Ok(opus) = crate::runtime_env::var("ANTHROPIC_DEFAULT_OPUS_MODEL") {
            return Some(opus);
        }
    }
    provider_model_id(fallback)
}

fn classify(failure: crate::api::ModelProbeFailure, model: &str) -> Probe {
    use crate::api::ModelProbeFailure;
    let not_found = |suggest: bool| {
        let hint = suggest.then(|| third_party_fallback(model)).flatten().map(|other| format!(". Try '{other}' instead")).unwrap_or_default();
        Probe { not_found: true, ..Probe::invalid(format!("Model '{model}' not found{hint}")) }
    };
    let (status, body) = match failure {
        ModelProbeFailure::Connection => return Probe::invalid("Network error. Please check your internet connection.".into()),
        ModelProbeFailure::Other(message) => return Probe::invalid(format!("Unable to validate model: {message}")),
        ModelProbeFailure::Status { status, body } => (status, body),
    };
    let parsed = serde_json::from_str::<Value>(&body).ok();
    let kind = parsed.as_ref().and_then(|value| value.pointer("/error/type")).and_then(Value::as_str);
    let message = parsed.as_ref().and_then(|value| value.pointer("/error/message")).and_then(Value::as_str);
    if status == 404 {
        return not_found(true);
    }
    if status == 401 {
        return Probe::invalid("Authentication failed. Please check your API credentials.".into());
    }

    if status == 403 && kind == Some("permission_error") && body.contains("model:") {
        return Probe { permission_denied: true, ..Probe::invalid(format!("Model '{model}' isn't available for your account")) };
    }
    let text = match message {
        Some(message) => format!("{status} {message}"),
        None if body.trim().is_empty() => format!("API error (status {status})"),
        None => format!("{status} {}", body.trim_end()),
    };
    let text = text.trim_end_matches(['.', '!', '?', '\u{2026}']);
    Probe::invalid(format!("API error: {text} \u{b7} model not changed"))
}

async fn probe(api: &crate::api::ApiClient, model: &str, force: bool, skip_entitlements: bool) -> Probe {
    let name = model.trim();
    if name.is_empty() {
        return Probe::invalid("Model name cannot be empty".into());
    }
    let check = Check { skip_entitlements, ..Check::default() };
    if !allowed_by(name, &check, &Settings::load()) {
        return Probe::invalid(format!("Model '{name}' is not in the list of available models"));
    }
    if !force {
        let custom = crate::runtime_env::var("ANTHROPIC_CUSTOM_MODEL_OPTION").ok();
        if ALIASES.contains(&name.to_lowercase().as_str()) || custom.as_deref() == Some(name) || VALIDATED.lock().iter().any(|seen| seen == name) {
            return Probe::valid();
        }
    }
    let custom_host = matches!(super::provider(), super::Provider::FirstParty) && !first_party_host();
    if !custom_host && name.chars().any(|ch| ch.is_whitespace() || ch.is_control() || matches!(ch, '\u{ad}' | '\u{200b}'..='\u{200f}' | '\u{2060}'..='\u{2064}' | '\u{feff}')) {
        return Probe { not_found: true, ..Probe::invalid(format!("Model '{name}' not found")) };
    }
    match api.probe_model(name, None).await {
        Ok(()) => {
            let mut seen = VALIDATED.lock();
            if !seen.iter().any(|known| known == name) {
                seen.push(name.to_string());
            }
            Probe::valid()
        }
        Err(failure) => classify(failure, name),
    }
}

pub(crate) async fn validate_advisor(api: &crate::api::ApiClient, model: &str) -> Result<(), String> {
    let answer = probe(api, model, false, false).await;
    if answer.valid { Ok(()) } else { Err(answer.error) }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Reprobe {
    DeniedByPolicy,
    DeniedByServer,
    ProbeFailed,
    Overturned,
}

pub async fn reprobe_entitlement(api: &crate::api::ApiClient, model: &str) -> Reprobe {
    let settings = Settings::load();
    if !allowed_by(model, &Check { skip_entitlements: true, ..Check::default() }, &settings) {
        return Reprobe::DeniedByPolicy;
    }
    let target = if takes_alias(model) { resolve(model) } else { model.to_string() };
    if takes_alias(&target) {
        return Reprobe::DeniedByPolicy;
    }
    let key = entitlement_key(&target);
    if REPROBES.lock().confirmed.get(&key).is_some_and(|at| at.elapsed() < RECHECK_WINDOW) {
        return Reprobe::DeniedByServer;
    }
    let generation = REPROBES.lock().generation;
    let Ok(answer) = tokio::time::timeout(Duration::from_secs(15), probe(api, &target, true, true)).await else {
        return Reprobe::ProbeFailed;
    };
    let account_changed = REPROBES.lock().generation != generation;
    if account_changed {
        VALIDATED.lock().retain(|seen| seen != target.trim());
    }
    if !answer.valid && !answer.not_found && !answer.permission_denied {
        return Reprobe::ProbeFailed;
    }
    if account_changed {
        return if answer.valid { Reprobe::Overturned } else { Reprobe::DeniedByServer };
    }
    let naming: Vec<String> = access_rows()
        .iter()
        .filter(|row| refused_among(model, &deny_keys([*row]), &settings))
        .map(|(name, _)| entitlement_key(name))
        .collect();
    let now = Instant::now();
    {
        let mut reprobes = REPROBES.lock();
        if !answer.valid {
            reprobes.confirmed.insert(key, now);
            for row in naming {
                reprobes.confirmed.insert(row, now);
            }
            return Reprobe::DeniedByServer;
        }
        reprobes.confirmed.remove(&key);
        for row in naming {
            reprobes.overturned.insert(row, now);
        }
    }
    let _ = crate::config::transact_global(|root| {
        if let Some(rows) = root.get_mut("modelAccessCache").and_then(Value::as_array_mut) {
            rows.retain(|row| {
                let (Some(name), Some(entitled)) = (row.get("apiName").and_then(Value::as_str), row.get("entitled").and_then(Value::as_bool)) else {
                    return true;
                };
                !refused_among(model, &deny_keys([&(name.to_string(), entitled)]), &settings)
            });
        }
        Ok(())
    });
    crate::config::refresh_bootstrap(!crate::transcript::interactive()).await;
    Reprobe::Overturned
}

pub enum TurnModel {
    Keep,
    StepDown(String),
    Refused,
}

fn honor(model: &str) {
    let mut reprobes = REPROBES.lock();
    reprobes.honored.insert(model.to_string());
    if !reprobes.refused.contains(model) {
        return;
    }
    let now = Instant::now();
    if reprobes.contested.values().any(|until| until.is_none_or(|until| until > now)) {
        return;
    }
    reprobes.refused.remove(model);
}

fn contest(api: &crate::api::ApiClient, model: &str, settings: &Settings) -> bool {
    {
        let reprobes = REPROBES.lock();
        if !reprobes.honored.contains(model) || reprobes.refused.contains(model) {
            return false;
        }
    }
    if !allowed_by(model, &Check { skip_entitlements: true, ..Check::default() }, settings) {
        return false;
    }
    let mut keys = Vec::new();
    {
        let mut reprobes = REPROBES.lock();
        for row in access_rows().iter().filter(|(_, entitled)| !entitled) {
            if !refused_among(model, &deny_keys([row]), settings) {
                continue;
            }
            let key = entitlement_key(&row.0);
            if reprobes.confirmed.get(&key).is_some_and(|at| at.elapsed() < RECHECK_WINDOW) {
                reprobes.refused.insert(model.to_string());
                return false;
            }
            keys.push(key);
        }
        if keys.is_empty() {
            return false;
        }
        for key in &keys {
            reprobes.contested.insert(key.clone(), None);
        }
    }
    let (api, model) = (api.clone(), model.to_string());
    tokio::spawn(async move {
        let generation = REPROBES.lock().generation;
        let outcome = reprobe_entitlement(&api, &model).await;
        let mut reprobes = REPROBES.lock();
        if reprobes.generation != generation {
            return;
        }
        match outcome {
            Reprobe::ProbeFailed => {
                let until = Instant::now() + CONTEST_WINDOW;
                for key in keys {
                    reprobes.contested.insert(key, Some(until));
                }
            }
            Reprobe::Overturned => {
                for key in &keys {
                    reprobes.contested.remove(key);
                }
            }
            Reprobe::DeniedByServer | Reprobe::DeniedByPolicy => {
                for key in &keys {
                    reprobes.contested.remove(key);
                }
                reprobes.refused.insert(model.clone());
                drop(reprobes);
                let using = step_down(&model).unwrap_or_else(crate::agent::default_model);
                REPROBES.lock().notices.push(restricted_text(&model, &using));
            }
        }
    });
    true
}

pub fn turn_model(api: &crate::api::ApiClient, model: &str) -> TurnModel {
    let settings = Settings::load();
    match enforced_by(model, &settings) {
        Some(true) => return TurnModel::Keep,
        Some(false) => {}
        None if allowed_by(model, &Check::default(), &settings) => {
            honor(model);
            return TurnModel::Keep;
        }
        None if contest(api, model, &settings) => return TurnModel::Keep,
        None => {}
    }
    match step_down(model) {
        Some(stepped) => TurnModel::StepDown(stepped),
        None => TurnModel::Refused,
    }
}

pub fn take_session_notices() -> Vec<String> {
    std::mem::take(&mut REPROBES.lock().notices)
}

pub(crate) async fn check_cloud_pick(api: &crate::api::ApiClient, target: &str) -> Result<(), String> {
    let generation = REPROBES.lock().generation;
    let answer = tokio::time::timeout(Duration::from_secs(15), probe(api, target, true, false)).await;
    let changed = generation != REPROBES.lock().generation;
    if changed {
        VALIDATED.lock().retain(|name| name != target.trim());
    }
    checked_pick(answer.ok(), changed)
}

fn checked_pick(answer: Option<Probe>, changed: bool) -> Result<(), String> {
    match answer {
        Some(answer) if !changed && answer.valid => Ok(()),
        Some(answer) if !changed => Err(answer.error),
        _ => Err("Couldn't check whether your account can use this model. Try again.".into()),
    }
}

pub async fn switch(name: &str, api: &crate::api::ApiClient) -> Result<Pick, String> {
    if name == "default" {
        let default = crate::agent::default_model();
        if let Some(refusal) = default_refusal(&default, Moment::Switch) {
            return Err(refusal);
        }
        if super::ladder::ladder_provider() {
            check_cloud_pick(api, &default).await?;
        }
        return Ok(Pick { model: None, substituted_from: None });
    }
    if let Some(refusal) = one_m_refusal(name) {
        return Err(refusal);
    }
    let command = slash("model");
    let mut model = name.to_string();
    let mut substituted_from = None;
    if entitlement_refused(&model) {
        match step_down(&model) {
            Some(stepped) => {
                substituted_from = Some(model);
                model = stepped;
            }
            None if reprobe_entitlement(api, &model).await == Reprobe::Overturned => {}
            None => {
                let next = match &command {
                    Some(run) => format!("Run {run} to choose a different model."),
                    None => "Switch to a different model.".into(),
                };
                return Err(format!("Model '{model}' is restricted by your organization's settings. {next}"));
            }
        }
    } else if !allowed(&model) {
        let Some(stepped) = step_down(&model) else {
            return Err(format!("Model '{model}' is not available. Your organization restricts model selection."));
        };
        substituted_from = Some(model);
        model = stepped;
    }
    if let Some(refusal) = one_m_unbillable(&model) {
        return Err(refusal);
    }
    let picked = |model: String| if takes_alias(&model) { model.trim().to_lowercase() } else { model };
    match served_refusal(&model) {
        Some(Served::Disabled(reason)) => {
            let reason = if reason.is_empty() { ".".to_string() } else { format!(". {reason}") };
            return Err(format!("Model '{model}' is not currently available for your account{reason}"));
        }
        Some(Served::Absent(shown)) => {
            let target = if takes_alias(&model) { resolve(&model) } else { model.clone() };
            let answer = probe(api, &target, true, false).await;
            if !answer.valid {
                if !answer.not_found {
                    return Err(answer.error);
                }
                let next = match &command {
                    Some(run) => format!("Run {run} to pick another model."),
                    None => "Switch to a different model.".into(),
                };
                return Err(format!("{shown} isn't available for your account yet. {next}"));
            }
            return Ok(Pick { model: Some(picked(model)), substituted_from });
        }
        None => {}
    }
    if super::ladder::ladder_provider() {
        check_cloud_pick(api, &resolve(&model)).await?;
        return Ok(Pick { model: Some(picked(model)), substituted_from });
    }
    if takes_alias(&model) {
        return Ok(Pick { model: Some(picked(model)), substituted_from });
    }
    let answer = probe(api, &model, false, false).await;
    if !answer.valid {
        return Err(answer.error);
    }
    Ok(Pick { model: Some(model), substituted_from })
}

fn pin_name(model: &str) -> String {
    if let Some(pair) = pair(model) {
        return pair.label.into();
    }
    let id = if is_alias(model) { resolve(model) } else { model.to_string() };
    super::display(&id).unwrap_or(id)
}

fn differs(picked: &str, pinned: &str) -> bool {
    let (a, b) = (resolve(picked), resolve(pinned));
    pair(picked).is_some() || picked == "haiku" || super::canonical(&a) != super::canonical(&b) || lower(&a).ends_with("[1m]") != lower(&b).ends_with("[1m]")
}

fn org_cache() -> Option<(String, bool)> {
    if !matches!(super::provider(), super::Provider::FirstParty) || crate::tips::provider() == "gateway" {
        return None;
    }
    let root = crate::config::read_global_root();
    let cache = root.get("orgModelDefaultCache")?.as_object()?;
    let name = cache.get("name")?.as_str()?;
    for key in ["updated_at", "data_source"] {
        cache.get(key)?.as_str()?;
    }
    let overrides = cache.get("override_user_selection")?.as_bool()?;
    let account = root.pointer("/oauthAccount/organizationUuid").and_then(Value::as_str);
    if let (Some(cached), Some(account)) = (cache.get("orgUuid").and_then(Value::as_str), account) {
        if cached != account {
            return None;
        }
    }
    let name: String = name.chars().filter(|ch| !matches!(*ch as u32, 0..=0x1f | 0x7f..=0x9f)).collect();
    Some((name, overrides))
}

fn recognized(name: &str) -> bool {
    let custom = crate::env_registry::env_str("ANTHROPIC_CUSTOM_MODEL_OPTION");
    is_alias(&lower(name))
        || super::info(name).is_some()
        || custom.is_some_and(|custom| same(&custom, name))
        || model_options().iter().any(|row| row.value.as_deref().is_some_and(|value| same(value, name)))
}

fn org_default() -> Option<(String, bool)> {
    let (name, overrides) = org_cache()?;
    if !overrides {
        return None;
    }
    if !recognized(&name) {
        return Some((crate::agent::default_model(), false));
    }
    org_default_setting(&Settings::load()).map(|model| (model, true))
}

pub fn pin_note(picked: Option<&str>, saved: bool, color: bool) -> String {
    let dim = |text: &str| if color { format!("\x1b[2m{}\x1b[22m", text.replace('\n', "\x1b[22m\n\x1b[2m")) } else { text.to_string() };
    let line = |lead: &str, model: &str, tail: &str| format!("{}`{}`{}", dim(&format!("\n     {lead}")), pin_name(model), dim(tail));
    let env_pin = crate::runtime_env::var("ANTHROPIC_MODEL").ok().filter(|value| !value.is_empty());
    if saved {
        if let Some(env_pin) = env_pin.as_deref().filter(|pin| allowed(pin)) {
            let next = picked.map_or_else(crate::agent::default_model, str::to_string);
            if differs(&next, env_pin) {
                return line("ANTHROPIC_MODEL is set to ", env_pin, " \u{2014} new sessions use that while it is set");
            }
        }
    }
    let org_line = |(model, own): &(String, bool)| {
        if *own {
            line("Your organization's default (", model, ") applies on restart")
        } else {
            line("Your organization's default model isn't available in this build, so the standard default (", model, ") applies on restart")
        }
    };
    let source = crate::config::setting_by_source("model").pop();
    let env_model = env_pin.is_some();
    let kind = source.as_ref().map(|(kind, _)| kind.as_str());
    if !matches!(kind, Some("projectSettings" | "localSettings" | "policySettings")) {
        return match (org_default(), picked) {
            (Some(org), Some(picked)) if kind != Some("flagSettings") && !env_model && differs(picked, &org.0) => org_line(&org),
            _ => String::new(),
        };
    }
    if kind != Some("policySettings") && !env_model {
        if let Some(org) = org_default() {
            return match picked {
                Some(picked) if differs(picked, &org.0) => org_line(&org),
                _ => String::new(),
            };
        }
    }
    let Some(pinned) = source.as_ref().and_then(|(_, value)| value.as_str()) else { return String::new() };
    if picked == Some(pinned) {
        return String::new();
    }
    let file = match kind {
        Some("policySettings") => "Managed settings".to_string(),
        Some("projectSettings") => std::path::Path::new(".claude").join("settings.json").display().to_string(),
        _ => std::path::Path::new(".claude").join("settings.local.json").display().to_string(),
    };
    line(&format!("{file} pins "), pinned, " \u{2014} that applies on restart")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings(available: Option<&[&str]>, exact: bool, denied: &[&str]) -> Settings {
        let mut policy = Map::new();
        if exact {
            policy.insert("availableModelsMatch".into(), Value::String("exact".into()));
        }
        if !denied.is_empty() {
            policy.insert("deniedModels".into(), serde_json::json!(denied));
        }
        Settings {
            available: available.map(|list| list.iter().map(|s| s.to_string()).collect()),
            overrides: Map::new(),
            policy,
            paired: None,
            deny_overrides: None,
            unentitled: HashSet::new(),
        }
    }

    fn ok(model: &str, settings: &Settings) -> bool {
        allowed_by(model, &Check::default(), settings)
    }

    #[test]
    fn a_rule_of_the_organization_judges_the_version_that_an_alias_sends() {
        if !crate::runtime_env::alone("model::access::tests::a_rule_of_the_organization_judges_the_version_that_an_alias_sends") {
            return;
        }
        super::super::newest_tests::install_newer_models();
        assert!(ok("opus", &settings(None, false, &[])), "no rule");

        for alias in ["opus", "opus[1m]", "best"] {
            assert!(denied_by(alias, &settings(None, false, &["claude-opus-9", "claude-fable-9"])), "{alias} is denied");
        }
        assert!(!denied_by("opus", &settings(None, false, &["claude-opus-5-5"])), "a rule for another version");

        let only = |id: &str| [id.to_string()];
        for env_free in [false, true] {
            let allows = |id: &str| {
                let list = only(id);
                allowed_by("opus", &Check { allowlist: Some(&list), env_free, ..Check::default() }, &settings(None, false, &[]))
            };
            assert!(allows("claude-opus-9"), "env_free: {env_free}");
            assert!(!allows("claude-opus-5-5"), "env_free: {env_free}");
        }
    }

    #[test]
    fn a_listed_plan_setting_does_not_narrow_the_family_it_ends_with() {
        if !crate::runtime_env::alone("model::access::tests::a_listed_plan_setting_does_not_narrow_the_family_it_ends_with") {
            return;
        }
        let sonnet = super::super::family_default("sonnet");
        assert!(ok("claude-sonnet-4-5", &settings(Some(&["sonnet", "fablesonnet"]), false, &[])), "the list permits every version");
        assert!(!ok(&sonnet, &settings(Some(&["sonnet", "claude-sonnet-4-5"]), false, &[])), "a version narrows it");
    }

    #[test]
    fn organization_default_resolves_the_alias_and_overrides_only_saved_choices() {
        let settings = settings(None, false, &[]);
        let org = org_pick("sonnet", &settings).unwrap();
        assert_eq!(org, super::super::family_default("sonnet"));
        assert_ne!(org, "sonnet");
        for source in ["userSettings", "projectSettings", "localSettings"] {
            assert!(overrides_saved_model(source, true));
            assert!(!overrides_saved_model(source, false));
        }
        for source in ["flagSettings", "policySettings"] {
            assert!(!overrides_saved_model(source, true));
        }
    }

    #[test]
    fn a_model_the_gateway_or_a_setting_names_skips_the_catalog_checks() {
        let row = |value: &str, disabled: bool| super::super::PickerRow { value: value.into(), label: value.into(), desc: String::new(), disabled, overflow: false };
        let gateway = [row("acme-claude-1", false), row("claude-sonnet-9", true)];
        assert!(named_outside_catalog(["ACME-claude-1[1m]", "ACME-claude-1[1m]"], &gateway, &[]));
        assert!(named_outside_catalog(["sonnet", "acme-claude-1"], &gateway, &[]));
        assert!(!named_outside_catalog(["claude-sonnet-9", "claude-sonnet-9"], &gateway, &[]));
        assert!(named_outside_catalog(["claude-sonnet-9", "claude-sonnet-9"], &gateway, &["claude-sonnet-9[1m]".to_string()]));
        assert!(!named_outside_catalog(["claude-opus-9", "claude-opus-9"], &gateway, &["claude-sonnet-9".to_string()]));
    }

    #[test]
    fn a_cloud_pick_requires_an_answer_for_the_current_account() {
        use crate::api::ModelProbeFailure;
        for status in [403, 404] {
            let refusal = classify(ModelProbeFailure::Status { status, body: String::from("Access denied") }, "claude-opus-4-8");
            assert!(checked_pick(Some(refusal), false).is_err());
        }
        assert!(checked_pick(None, false).is_err());
        assert!(checked_pick(Some(Probe::valid()), true).is_err());
        assert!(checked_pick(Some(Probe::valid()), false).is_ok());
    }

    #[test]
    fn a_400_not_found_body_is_an_api_error_not_a_missing_name() {
        let body = serde_json::json!({"error": {"type": "not_found_error", "message": "model: claude-opus-9"}}).to_string();
        let probe = classify(crate::api::ModelProbeFailure::Status { status: 400, body: body.clone() }, "claude-opus-9");
        assert_eq!(probe.error, "API error: 400 model: claude-opus-9 \u{b7} model not changed");
        let probe = classify(crate::api::ModelProbeFailure::Status { status: 404, body }, "claude-opus-9");
        assert!(probe.error.starts_with("Model 'claude-opus-9' not found"));
    }

    #[test]
    fn parses_ids() {
        let id = parse_id("claude-opus-4-1-20250805").unwrap();
        assert_eq!((id.family.as_str(), id.major, id.minor, id.trailer), ("opus", 4, Some(1), None));
        let id = parse_id("claude-opus-4-20250514").unwrap();
        assert_eq!((id.major, id.minor), (4, None));
        let id = parse_id("claude-3-5-sonnet").unwrap();
        assert_eq!((id.family.as_str(), id.major, id.minor, id.legacy_order), ("sonnet", 3, Some(5), true));
        assert_eq!(parse_id("claude-opus-4-5-preview").unwrap().trailer.as_deref(), Some("-preview"));
        assert_eq!(parse_id("us.anthropic.claude-sonnet-4-5-20250929-v1:0").unwrap().minor, Some(5));
        assert!(parse_id("xx.anthropic.claude-sonnet-4-5").is_none());
        assert!(parse_id("gpt-4").is_none());
    }

    #[test]
    fn prefix_and_exact_matching() {
        let prefix = settings(Some(&["claude-opus-5", "sonnet"]), false, &[]);
        assert!(ok("claude-opus-5-5", &prefix));
        assert!(ok("claude-sonnet-4-5", &prefix));
        assert!(!ok("claude-haiku-5-5", &prefix));
        let exact = settings(Some(&["claude-opus-5"]), true, &[]);
        assert!(ok("claude-opus-5", &exact));
        assert!(!ok("claude-opus-5-5", &exact));
        assert!(!ok("anything", &settings(Some(&[]), false, &[])));
        assert!(ok("anything", &settings(None, false, &[])));
    }

    #[test]
    fn denies_families_and_versions() {
        let deny = settings(None, false, &["haiku", "claude-opus-4"]);
        assert!(!ok("claude-haiku-5-5", &deny));
        assert!(!ok("claude-opus-4-1", &deny));
        assert!(ok("claude-opus-5-5", &deny));
    }

    #[test]
    fn the_newest_allowed_walk_stops_at_a_retired_model() {
        let sonnets = settings(Some(&["sonnet"]), false, &["claude-sonnet-5-6", "claude-sonnet-5-5"]);
        assert_eq!(newest_in("sonnet", &sonnets, |_| false).as_deref(), Some("claude-sonnet-5"));
        assert_eq!(newest_in("sonnet", &sonnets, |id| id == "claude-sonnet-5"), None);
        assert_eq!(newest_in("sonnet", &sonnets, |id| id == "claude-sonnet-5-5"), None);
        assert_eq!(newest_in("sonnet", &sonnets, |id| id == "claude-sonnet-4-6").as_deref(), Some("claude-sonnet-5"));
    }

    #[test]
    fn messages() {
        assert_eq!(shown(""), "(unrecognized model name)");
        assert_eq!(
            restricted_text("opus", "claude-sonnet-5-5"),
            "Model \"opus\" is restricted by your organization's settings. Using claude-sonnet-5-5 instead."
        );
    }
}
