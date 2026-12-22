use std::{sync::LazyLock, time::Duration};

use serde_json::{json, Map, Value};

use super::state::{self, Account, HeadlessLaunch, Kept, Principal, Settled, TurnedOff, Veto};
use super::text::KEY;

const RESTART: &str = "CLAUDE_CODE_EXPERIMENTAL_CODE_MODE_RESTART";
const RESTARTED_FROM: &str = "CLAUDE_CODE_EXPERIMENTAL_CODE_MODE_RESTARTED_FROM";
const RETRIED: &str = "retried";
const OPT_IN_WAIT: Duration = Duration::from_millis(5000);
const DRAIN_BUDGET: Duration = Duration::from_millis(2000);
pub const GATE: &str = "tengu_rustling_blossom";

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    Unset,
    Off,
    On,
    Bad,
}

pub fn classify(value: Option<&str>) -> Kind {
    let Some(value) = value else { return Kind::Unset };
    let value = value.trim();
    let lower = value.to_ascii_lowercase();
    if value.is_empty() || matches!(lower.as_str(), "0" | "false" | "no" | "off") {
        Kind::Off
    } else if matches!(lower.as_str(), "1" | "true" | "yes" | "on") {
        Kind::On
    } else {
        Kind::Bad
    }
}

fn js_string(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Null => "null".into(),
        Value::Bool(flag) => flag.to_string(),
        Value::Number(number) => number.to_string(),
        Value::Array(items) => items.iter().map(|item| if item.is_null() { String::new() } else { js_string(item) }).collect::<Vec<_>>().join(","),
        Value::Object(_) => "[object Object]".into(),
    }
}

fn env_entry<'a>(env: &'a Map<String, Value>, key: &str) -> Option<&'a Value> {
    env.get(key).or_else(|| env.iter().find(|(name, _)| name.to_uppercase() == key).map(|(_, value)| value))
}

fn opt_in_in(settings: &Value) -> Option<String> {
    let env = settings.get("env")?.as_object()?;
    env_entry(env, KEY).map(js_string)
}

fn kind_in(settings: Option<&Value>) -> Kind {
    classify(settings.and_then(opt_in_in).as_deref())
}

#[derive(Clone, Copy, Debug)]
pub struct Sources {
    pub flag: Kind,
    pub user: Kind,
    pub shell: Kind,
    pub root: Kind,
    pub managed_on: bool,
    pub managed_blocks: bool,
    pub effective: Kind,
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Te {
    NotAsked { turned_off_in: Option<TurnedOff> },
    Refused(&'static str),
    Asked { source: &'static str },
}

pub fn te(sources: &Sources) -> (Te, Option<&'static str>) {
    if sources.shell == Kind::Off {
        let turned_off_in = if sources.managed_blocks { TurnedOff::Managed } else { TurnedOff::Shell };
        return (Te::NotAsked { turned_off_in: Some(turned_off_in) }, None);
    }
    if [sources.flag, sources.user, sources.shell].contains(&Kind::Off) || sources.root == Kind::Off {
        return (Te::NotAsked { turned_off_in: Some(TurnedOff::Settings) }, None);
    }
    // A shell value that managed settings or `~/.claude.json` also set is not
    // the user's own consent.
    let n = sources.root == Kind::On || sources.managed_on;
    let found = [("flagSettings", sources.flag), ("userSettings", sources.user), ("shell", sources.shell)]
        .into_iter()
        .find(|&(source, kind)| kind != Kind::Unset && !(source == "shell" && kind == Kind::On && n));
    let blocked = sources.managed_blocks;
    let Some((source, kind)) = found else {
        if blocked {
            return (Te::NotAsked { turned_off_in: Some(TurnedOff::Managed) }, None);
        }
        if sources.shell != Kind::On {
            return (Te::NotAsked { turned_off_in: None }, None);
        }
        return (Te::Refused("own_settings"), Some("shell"));
    };
    if blocked {
        return (Te::Refused("admin"), Some(source));
    }
    if kind == Kind::Bad || sources.effective == Kind::Bad {
        return (Te::Refused("bad_value"), Some(source));
    }
    if sources.effective != Kind::On {
        return (Te::NotAsked { turned_off_in: Some(TurnedOff::Settings) }, Some(source));
    }
    (Te::Asked { source }, Some(source))
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Model {
    pub family: String,
    pub major: u32,
    pub minor: Option<u32>,
    pub trailer: bool,
}

pub fn parse_model(value: &str) -> Option<Model> {
    let lower = value.trim().to_lowercase();
    if lower.is_empty() || lower.chars().any(char::is_whitespace) {
        return None;
    }
    let mut text = lower.as_str();
    for suffix in ["[1m]", "[2m]"] {
        if let Some(stripped) = text.strip_suffix(suffix) {
            text = stripped;
            break;
        }
    }
    if let Some(at) = text.rfind('/') {
        text = &text[at + 1..];
    }
    static ANTHROPIC: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"^(?:([a-z-]+)\.)?anthropic\.(claude-.*)$").unwrap());
    static FAMILY_FIRST: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"^claude-([a-z]+)-(\d{1,2})(?:-(\d{1,2}))?").unwrap());
    static VERSION_FIRST: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"^claude-(\d{1,2})(?:-(\d{1,2}))?-([a-z]+)").unwrap());
    static STAMP: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"^(?:-fast|-latest)?(?:-v\d{1,3}@\d{8}|[-@]\d{8})?(?:-v\d{1,3}(?::\d{1,3})?)?$").unwrap());
    if let Some(caps) = ANTHROPIC.captures(text) {
        if let Some(region) = caps.get(1).map(|m| m.as_str()) {
            if !["us", "eu", "apac", "jp", "au", "us-gov", "global"].contains(&region) {
                return None;
            }
        }
        text = caps.get(2)?.as_str();
    }
    // `(?!\d)` after each number: a longer digit run is no version.
    let (base_len, family, major, minor) = if let Some(caps) = FAMILY_FIRST.captures(text) {
        let major = caps.get(2)?;
        let major_next = text[major.end()..].chars().next();
        if major_next.is_some_and(|c| c.is_ascii_digit()) {
            return None;
        }
        let minor = caps.get(3).filter(|m| !text[m.end()..].chars().next().is_some_and(|c| c.is_ascii_digit()));
        let base_len = match caps.get(3) {
            Some(m) if minor.is_some() => m.end(),
            _ => major.end(),
        };
        (base_len, caps.get(1)?.as_str().to_string(), major.as_str().parse().ok()?, minor.and_then(|m| m.as_str().parse().ok()))
    } else if let Some(caps) = VERSION_FIRST.captures(text) {
        let whole = caps.get(0)?;
        (whole.end(), caps.get(3)?.as_str().to_string(), caps.get(1)?.as_str().parse().ok()?, caps.get(2).and_then(|m| m.as_str().parse().ok()))
    } else {
        return None;
    };
    let rest = &text[base_len..];
    if !rest.is_empty() && !rest.starts_with(['-', '@']) {
        return None;
    }
    Some(Model { family, major, minor, trailer: !rest.is_empty() && !STAMP.is_match(rest) })
}

pub fn accepted_model(ids: &[&str]) -> bool {
    ids.iter().any(|id| {
        let Some(model) = parse_model(id).filter(|model| !model.trailer) else { return false };
        let minor = if model.family == "fable" || model.family == "mythos" { 2 } else { 5 };
        (model.major, model.minor.unwrap_or(0)) >= (5, minor)
    })
}

fn anthropic_model(id: &str) -> bool {
    let canonical = crate::model::canonical(id);
    parse_model(id).is_some() || crate::model::family_alias(id).is_some() || canonical.starts_with("claude-")
}

pub fn model_allowed(model: &str, first_party: bool) -> bool {
    accepted_model(&[model]) || (!first_party && !anthropic_model(model))
}

#[derive(Clone, Debug, Default)]
pub struct Inputs {
    pub headless: bool,
    pub model: String,
    pub thin_client: bool,
    pub teammate: bool,
    pub resuming: bool,
    pub worker_or_spare: bool,
    pub tools_leave_out: bool,
    pub remote_env: bool,
    pub entrypoint: Option<String>,
    pub asked_by_code_tab: bool,
    pub flag_override: bool,
    pub unix_socket: bool,
    pub background_job: bool,
    pub demo: bool,
    pub sdk_no_prefix: bool,
    pub provider_refused: bool,
    pub first_party: bool,
    pub direct_first_party: bool,
    pub credentials: bool,
    pub hipaa: bool,
}

pub fn eligibility(inputs: &Inputs, check_engine: bool) -> Option<&'static str> {
    if inputs.remote_env {
        return Some("entrypoint");
    }
    let sdk = ["sdk-cli", "sdk-ts", "sdk-py"];
    let wrong_entrypoint = if inputs.headless {
        (!sdk.contains(&inputs.entrypoint.as_deref().unwrap_or("")) || inputs.asked_by_code_tab) && !inputs.flag_override
    } else {
        inputs.entrypoint.as_deref() != Some("cli")
    };
    if wrong_entrypoint || inputs.worker_or_spare || inputs.thin_client || inputs.unix_socket {
        return Some("entrypoint");
    }
    // A session moved or copied to the background resumes its conversation
    // and keeps the mode; only a new background job goes without it.
    if (inputs.background_job && !inputs.resuming) || inputs.teammate {
        return Some("unattended");
    }
    if !inputs.headless && inputs.demo {
        return Some("no_setup");
    }
    if inputs.headless && inputs.sdk_no_prefix {
        return Some("unprefixed_tools");
    }
    if inputs.tools_leave_out {
        return Some("tools");
    }
    if (check_engine || state::with(|core| core.engine_checked)) && !engine_check() {
        return Some("engine");
    }
    if inputs.provider_refused {
        return Some("provider");
    }
    if inputs.direct_first_party && inputs.credentials {
        return Some("credentials");
    }
    if inputs.hipaa {
        return Some("compliance");
    }
    (!model_allowed(&inputs.model, inputs.direct_first_party)).then_some("model")
}

fn engine_check() -> bool {
    state::with(|core| core.engine_checked = true);
    super::engine_ready()
}

fn env_str(name: &str) -> Option<String> {
    crate::runtime_env::var(name).ok().map(|value| value.trim().to_string()).filter(|value| !value.is_empty())
}

fn env_on(name: &str) -> bool {
    classify(crate::runtime_env::var(name).ok().as_deref()) == Kind::On
}

fn process_env(name: &str) -> Option<String> {
    crate::runtime_env::var(name).ok().or_else(|| crate::runtime_env::vars().find(|(key, _)| key.to_uppercase() == name).map(|(_, value)| value))
}

fn own_api(url: &str) -> bool {
    url == "https://api.anthropic.com" || reqwest::Url::parse(url).ok().is_some_and(|url| {
        let host = url.host_str().unwrap_or_default();
        match url.port() {
            Some(port) => format!("{host}:{port}") == "api.anthropic.com",
            None => host == "api.anthropic.com",
        }
    })
}

fn own_api_host(url: &str) -> bool {
    reqwest::Url::parse(url).ok().and_then(|url| url.host_str().map(|host| host.trim_end_matches('.').to_string())).is_some_and(|host| own_api(&format!("https://{host}")))
}

fn base_url_is_own() -> bool {
    match crate::runtime_env::var("ANTHROPIC_BASE_URL") {
        Ok(url) if !url.is_empty() => own_api(&url),
        _ => true,
    }
}

fn first_party() -> bool {
    crate::tips::provider() == "firstParty"
        && (config_flag("_CLAUDE_CODE_ASSUME_FIRST_PARTY_BASE_URL") || base_url_is_own() || own_api_host(&crate::runtime_env::var("ANTHROPIC_BASE_URL").unwrap_or_default()))
}

fn config_flag(name: &str) -> bool {
    crate::config::env_flag(name).unwrap_or(false)
}

fn custom_headers(raw: &str) -> Vec<(String, String)> {
    raw.split(['\n']).filter_map(|line| {
        let line = line.trim_end_matches('\r');
        let colon = line.find(':')?;
        let name = line[..colon].trim();
        (!name.is_empty()).then(|| (name.to_string(), line[colon + 1..].trim().to_string()))
    }).collect()
}

fn credential_overrides() -> bool {
    let helper = crate::config::settings_sources().iter().any(|(name, doc)| {
        matches!(name.as_str(), "userSettings" | "flagSettings" | "policySettings") && doc.get("apiKeyHelper").and_then(Value::as_str).is_some_and(|helper| !helper.trim().is_empty())
    });
    let headers = custom_headers(&crate::runtime_env::var("ANTHROPIC_CUSTOM_HEADERS").unwrap_or_default());
    helper || headers.iter().any(|(name, _)| matches!(name.to_lowercase().as_str(), "x-api-key" | "authorization"))
}

fn government_host(url: Option<&str>) -> bool {
    url.and_then(|url| reqwest::Url::parse(url).ok()).and_then(|url| url.host_str().map(|host| host.trim_end_matches('.').to_string()))
        .is_some_and(|host| matches!(host.as_str(), "claude.fedstart.com" | "claude.palantirfedstart.com"))
}

fn special_token(value: Option<&str>) -> bool {
    value.is_some_and(|value| value.starts_with("fig_"))
}

fn government_env(get: &dyn Fn(&str) -> Option<String>) -> bool {
    let headers = custom_headers(&get("ANTHROPIC_CUSTOM_HEADERS").unwrap_or_default());
    static BEARER: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"(?i)^bearer\s+").unwrap());
    let tokens = [get("ANTHROPIC_AUTH_TOKEN"), get("ANTHROPIC_API_KEY")]
        .into_iter()
        .chain(headers.into_iter().map(|(_, value)| Some(BEARER.replace(&value, "").into_owned())));
    get("CLAUDE_CODE_CUSTOM_OAUTH_URL").is_some_and(|url| !url.trim().is_empty())
        || government_host(get("ANTHROPIC_BASE_URL").as_deref())
        || tokens.into_iter().any(|token| special_token(token.as_deref().map(str::trim)))
}

fn tier_envs(per_source: &[(String, Value)]) -> Vec<Map<String, Value>> {
    let mut tiers: Vec<Map<String, Value>> = crate::managed_settings::all_tiers()
        .into_iter()
        .filter_map(|doc| doc.get("env").and_then(Value::as_object).cloned())
        .collect();
    if tiers.is_empty() {
        tiers = per_source.iter().filter(|(name, _)| name == "policySettings").filter_map(|(_, doc)| doc.get("env").and_then(Value::as_object).cloned()).collect();
    }
    tiers
}

fn identity_refused(tiers: &[Map<String, Value>]) -> bool {
    env_str("CLAUDE_CODE_CUSTOM_OAUTH_URL").is_some()
        || government_env(&|name| process_env(name))
        || tiers.iter().any(|env| government_env(&|name| env_entry(env, name).map(js_string)))
}

fn provider_routes(provider: &str) -> Vec<(&'static str, Option<fn(&str) -> String>, regex::Regex)> {
    const REGION: &str = "[a-z]{2,4}(?:-[a-z]{2,5})?-[a-z]+-\\d+";
    const FAMILY: &str = "[a-z]+(?:-[a-z]+\\d+)?";
    let domains = "(?:amazonaws\\.com|api\\.aws|amazonaws\\.com\\.cn|amazonaws\\.eu|c2s\\.ic\\.gov|sc2s\\.sgov\\.gov|cloud\\.adc-e\\.uk|csp\\.hci\\.ic\\.gov)";
    let aws = |service: &str| regex::Regex::new(&format!("^(?:vpce-[a-z0-9-]+\\.)?{service}(?:-fips)?\\.{REGION}\\.(?:vpce\\.)?{domains}$")).expect("static pattern");
    let build = |text: String| regex::Regex::new(&text).expect("static pattern");
    match provider {
        "bedrock" => ["ANTHROPIC_BEDROCK_BASE_URL", "AWS_ENDPOINT_URL_BEDROCK_RUNTIME", "AWS_ENDPOINT_URL_BEDROCK", "AWS_ENDPOINT_URL"].into_iter().map(|name| (name, None, aws("bedrock(?:-runtime)?"))).collect(),
        "mantle" => vec![("ANTHROPIC_BEDROCK_MANTLE_BASE_URL", None, aws("bedrock-mantle"))],
        "anthropicAws" => vec![("ANTHROPIC_AWS_BASE_URL", None, aws("aws-external-anthropic"))],
        "vertex" => vec![("ANTHROPIC_VERTEX_BASE_URL", None, build(format!("^(?:aiplatform|{FAMILY}-aiplatform|aiplatform\\.{FAMILY}\\.rep|[a-z0-9-]+\\.p)\\.googleapis\\.com$")))],
        "anthropicGoogleCloud" => vec![("ANTHROPIC_GOOGLE_CLOUD_BASE_URL", None, build(format!("^(?:claude|claude\\.{FAMILY}\\.rep|[a-z0-9-]+\\.p)\\.googleapis\\.com$")))],
        "foundry" => {
            let own = build("^[a-z0-9-]{2,64}\\.(?:services\\.ai|cognitiveservices|openai)\\.azure\\.(?:com|us|cn)$".to_string());
            fn resource(value: &str) -> String {
                format!("https://{value}.services.ai.azure.com")
            }
            vec![("ANTHROPIC_FOUNDRY_BASE_URL", None, own.clone()), ("ANTHROPIC_FOUNDRY_RESOURCE", Some(resource as fn(&str) -> String), own)]
        }
        _ => Vec::new(),
    }
}

fn provider_rerouted(provider: &str, get: &dyn Fn(&str) -> Option<String>) -> bool {
    provider_routes(provider).into_iter().any(|(name, url_of, own)| {
        let Some(value) = get(name).filter(|value| !value.is_empty()) else { return false };
        let url = url_of.map_or_else(|| value.clone(), |f| f(&value));
        match reqwest::Url::parse(&url) {
            Err(_) => true,
            Ok(url) => {
                let host = url.host_str().unwrap_or_default().to_lowercase();
                let host = host.trim_end_matches('.');
                !(own.is_match(host) && url.scheme() == "https")
            }
        }
    })
}

const CLOUD_PROVIDERS: [&str; 6] = ["bedrock", "vertex", "foundry", "anthropicAws", "anthropicGoogleCloud", "mantle"];
const PROVIDER_SWITCHES: [(&str, &str); 6] = [
    ("bedrock", "CLAUDE_CODE_USE_BEDROCK"),
    ("foundry", "CLAUDE_CODE_USE_FOUNDRY"),
    ("anthropicAws", "CLAUDE_CODE_USE_ANTHROPIC_AWS"),
    ("anthropicGoogleCloud", "CLAUDE_CODE_USE_ANTHROPIC_GOOGLE_CLOUD"),
    ("mantle", "CLAUDE_CODE_USE_MANTLE"),
    ("vertex", "CLAUDE_CODE_USE_VERTEX"),
];

fn mantle_beside(provider: &str) -> Option<&'static str> {
    (provider == "bedrock" && env_on("CLAUDE_CODE_USE_MANTLE")).then_some("mantle")
}

fn provider_gated(provider: &str, env: Option<&Map<String, Value>>) -> bool {
    let get = |name: &str| env.and_then(|env| env_entry(env, name).map(js_string)).or_else(|| crate::runtime_env::var(name).ok());
    if !CLOUD_PROVIDERS.contains(&provider) {
        return true;
    }
    if provider_rerouted(provider, &|name| if name.starts_with("ANTHROPIC_") { get(name) } else { None }) {
        return true;
    }
    let skip_and_keys: Option<(&str, &[&str])> = match provider {
        "foundry" => Some(("CLAUDE_CODE_SKIP_FOUNDRY_AUTH", &["ANTHROPIC_FOUNDRY_API_KEY", "ANTHROPIC_FOUNDRY_AUTH_TOKEN"])),
        "anthropicAws" => Some(("CLAUDE_CODE_SKIP_ANTHROPIC_AWS_AUTH", &["ANTHROPIC_AWS_API_KEY"])),
        "anthropicGoogleCloud" => Some(("CLAUDE_CODE_SKIP_ANTHROPIC_GOOGLE_CLOUD_AUTH", &[])),
        "mantle" => Some(("CLAUDE_CODE_SKIP_MANTLE_AUTH", &["AWS_BEARER_TOKEN_BEDROCK"])),
        _ => None,
    };
    let Some((skip, keys)) = skip_and_keys else { return false };
    let key = |name: &str| get(name).unwrap_or_default().contains("sk-ant-");
    classify(get(skip).as_deref()) == Kind::On
        || keys.iter().any(|name| key(name))
        || custom_headers(&get("ANTHROPIC_CUSTOM_HEADERS").unwrap_or_default()).iter().any(|(name, value)| name.to_lowercase() == "x-api-key" || value.contains("sk-ant-"))
}

fn source_routes_around(env: &Map<String, Value>) -> bool {
    let provider = crate::tips::provider();
    let base = env_entry(env, "ANTHROPIC_BASE_URL").map(js_string).unwrap_or_default();
    (!base.is_empty() && !own_api(&base))
        || env_entry(env, "ANTHROPIC_UNIX_SOCKET").map(js_string).is_some_and(|socket| !socket.is_empty())
        || PROVIDER_SWITCHES.iter().any(|(name, switch)| {
            (provider == *name || mantle_beside(provider) == Some(*name) || classify(env_entry(env, switch).map(js_string).as_deref()) == Kind::On) && provider_gated(name, Some(env))
        })
}

fn provider_blocked(tiers: &[Map<String, Value>]) -> bool {
    let provider = crate::tips::provider();
    if env_str("ANTHROPIC_UNIX_SOCKET").is_some() || tiers.iter().any(source_routes_around) {
        return true;
    }
    if provider == "firstParty" {
        // `!eH()`: a first-party provider reaching a custom address.
        return !base_url_is_own();
    }
    [provider, mantle_beside(provider).unwrap_or(provider)].into_iter().any(|name| provider_gated(name, None))
}

fn source_moves_requests(env: &Map<String, Value>) -> bool {
    let base = env_entry(env, "ANTHROPIC_BASE_URL").map(js_string);
    PROVIDER_SWITCHES.iter().any(|(_, switch)| classify(env_entry(env, switch).map(js_string).as_deref()) == Kind::On)
        || base.is_some_and(|base| !base.is_empty() && !own_api_host(&base))
}

fn hipaa() -> bool {
    crate::policy_limits::tainted("hipaa")
}

fn split_rules(list: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    for entry in list.iter().filter(|entry| !entry.is_empty()) {
        let mut current = String::new();
        let mut in_parens = false;
        for ch in entry.chars() {
            match ch {
                '(' => {
                    in_parens = true;
                    current.push(ch);
                }
                ')' => {
                    in_parens = false;
                    current.push(ch);
                }
                ',' if !in_parens => {
                    if !current.trim().is_empty() {
                        out.push(current.trim().to_string());
                    }
                    current.clear();
                }
                ' ' if !in_parens => {
                    if !current.trim().is_empty() {
                        out.push(current.trim().to_string());
                        current.clear();
                    }
                }
                _ => {
                    if !current.is_empty() || !ch.is_whitespace() {
                        current.push(ch);
                    }
                }
            }
        }
        if !current.trim().is_empty() {
            out.push(current.trim().to_string());
        }
    }
    out
}

fn rule_parts(rule: &str) -> (String, bool) {
    if !rule.contains('(') && !rule.contains(')') {
        return (tool_alias(rule), false);
    }
    let open = rule.find('(');
    let close = rule.rfind(')');
    let (Some(open), Some(close)) = (open, close) else { return (tool_alias(rule), false) };
    let name = &rule[..open];
    if close <= open || close != rule.len() - 1 || name.contains(['(', ')']) || name.is_empty() {
        return (tool_alias(rule), false);
    }
    let content = &rule[open + 1..close];
    (tool_alias(name), !(content.is_empty() || content == "*"))
}

fn tool_alias(name: &str) -> String {
    if name == "Eval" { "REPL".into() } else { name.to_string() }
}

fn names_repl(name: &str) -> bool {
    matches!(name, "REPL" | "Eval")
}

fn covers_repl(name: &str) -> bool {
    names_repl(name) || (name.contains('*') && wildcard_matches(name, "REPL"))
}

fn wildcard_matches(pattern: &str, text: &str) -> bool {
    let parts: Vec<&str> = pattern.split('*').collect();
    if parts.len() == 1 {
        return pattern == text;
    }
    let (first, last) = (parts[0], parts[parts.len() - 1]);
    if text.len() < first.len() + last.len() || !text.starts_with(first) || !text.ends_with(last) {
        return false;
    }
    let mut at = first.len();
    let end = text.len() - last.len();
    for middle in parts[1..parts.len() - 1].iter().filter(|part| !part.is_empty()) {
        match text[at..end].find(middle) {
            Some(found) => at += found + middle.len(),
            None => return false,
        }
    }
    true
}

fn whole_tool_rule(rule: &str) -> bool {
    let (name, has_content) = rule_parts(rule);
    !has_content && covers_repl(&name)
}

fn exclusions(list: &[String]) -> (Vec<String>, Vec<String>) {
    let (mut kept, mut excluded) = (Vec::new(), Vec::new());
    let mut at = 0;
    while at < list.len() {
        let mut entry = list[at].clone();
        at += 1;
        if !entry.starts_with('!') {
            kept.push(entry);
            continue;
        }
        let mut name = entry[1..].to_string();
        if name.is_empty() {
            match list.get(at) {
                None => continue,
                Some(next) if next.starts_with('!') || next.starts_with('(') => continue,
                Some(next) => {
                    entry = format!("!{next}");
                    name = next.clone();
                    at += 1;
                }
            }
        }
        let _ = entry;
        match name.find('(') {
            Some(0) => continue,
            Some(paren) => name.truncate(paren),
            None => {}
        }
        excluded.push(tool_alias(&name));
    }
    (kept, excluded)
}

fn base_tools_keep_repl(base: &[String], headless: bool) -> bool {
    if base.join(" ").trim().to_lowercase() == "default" {
        return true;
    }
    let (kept, excluded) = exclusions(&split_rules(base));
    (headless || kept.iter().any(|name| names_repl(name)) || kept.iter().any(|name| name == "preset:default")) && !excluded.iter().any(|name| covers_repl(name))
}

pub fn tool_options_leave_repl_out(restricted: bool, disallowed: &[String], base_tools: &[String], headless: bool, sources: &[(String, Value)]) -> bool {
    restricted
        || split_rules(disallowed).iter().any(|rule| whole_tool_rule(rule))
        || (!base_tools.is_empty() && !base_tools_keep_repl(base_tools, headless))
        || sources.iter().any(|(_, settings)| {
            settings.pointer("/permissions/deny").and_then(Value::as_array).is_some_and(|rules| rules.iter().filter_map(Value::as_str).any(whole_tool_rule))
        })
}

pub struct Launch<'a> {
    pub headless: bool,
    pub restricted: bool,
    pub disallowed_tools: &'a [String],
    pub base_tools: &'a [String],
    pub sources: &'a [(String, Value)],
    pub cli_model: Option<&'a str>,
    pub session_model: &'a str,
    pub default_model: &'a str,
    pub resolve_model: &'a dyn Fn(&str) -> String,
    pub thin_client: bool,
    pub teammate: bool,
    pub resuming: bool,
    pub worker_or_spare: bool,
}

fn entrypoint(headless: bool) -> Option<String> {
    match env_str("CLAUDE_CODE_ENTRYPOINT") {
        Some(value) if value == "local_agent" => Some("local-agent".into()),
        Some(value) if value == "cli" && headless => Some("sdk-cli".into()),
        Some(value) => Some(value),
        None if config_flag("CLAUDE_CODE_ACTION") => Some("claude-code-github-action".into()),
        None => Some(if headless { "sdk-cli" } else { "cli" }.into()),
    }
}

pub fn desktop_host() -> bool {
    matches!(env_str("CLAUDE_CODE_ENTRYPOINT").as_deref(), Some("claude-desktop" | "claude-desktop-3p")) && !env_on("CLAUDECODE")
}

impl Inputs {
    pub fn gather(launch: &Launch<'_>) -> Inputs {
        let flag = launch.sources.iter().find(|(name, _)| name == "flagSettings").map(|(_, doc)| doc);
        let tiers = tier_envs(launch.sources);
        let model = match launch.cli_model {
            None => launch.session_model.to_string(),
            Some(model) if model.trim().eq_ignore_ascii_case("default") => launch.default_model.to_string(),
            Some(model) => (launch.resolve_model)(model),
        };
        let first_party = first_party();
        Inputs {
            headless: launch.headless,
            model,
            thin_client: launch.thin_client,
            teammate: launch.teammate,
            resuming: launch.resuming,
            worker_or_spare: launch.worker_or_spare,
            tools_leave_out: tool_options_leave_repl_out(launch.restricted, launch.disallowed_tools, launch.base_tools, launch.headless, launch.sources),
            remote_env: env_on("CLAUDE_CODE_REMOTE"),
            entrypoint: entrypoint(launch.headless),
            asked_by_code_tab: flag.and_then(|doc| doc.get("env")).and_then(Value::as_object).is_some_and(|env| env_entry(env, "CLAUDE_CODE_ASKED_BY_CODE_TAB").is_some()),
            flag_override: false,
            unix_socket: env_str("ANTHROPIC_UNIX_SOCKET").is_some(),
            background_job: crate::runtime_env::var("CLAUDE_CODE_SESSION_KIND").as_deref() == Ok("bg"),
            demo: crate::demo_mode::rke(),
            sdk_no_prefix: env_on("CLAUDE_AGENT_SDK_MCP_NO_PREFIX"),
            provider_refused: identity_refused(&tiers) || provider_blocked(&tiers),
            first_party,
            direct_first_party: first_party && !tiers.iter().any(source_moves_requests),
            credentials: credential_overrides(),
            hipaa: hipaa(),
        }
    }

    fn refresh(&self, model: &str) -> Inputs {
        let per_source = crate::config::settings_sources();
        let tiers = tier_envs(&per_source);
        let first_party = first_party();
        Inputs {
            model: model.to_string(),
            provider_refused: identity_refused(&tiers) || provider_blocked(&tiers),
            first_party,
            direct_first_party: first_party && !tiers.iter().any(source_moves_requests),
            credentials: credential_overrides(),
            hipaa: hipaa(),
            ..self.clone()
        }
    }
}

fn sources_of(launch_sources: &[(String, Value)]) -> Sources {
    let get = |name: &str| launch_sources.iter().find(|(source, _)| source == name).map(|(_, doc)| doc);
    let root = crate::config::read_global_root();
    let tiers = tier_envs(launch_sources);
    let tier_kinds: Vec<Kind> = tiers.iter().map(|env| classify(env_entry(env, KEY).map(js_string).as_deref())).collect();
    let flag = kind_in(get("flagSettings"));
    let user = kind_in(get("userSettings"));
    let shell = classify(crate::config::launch_env_ci(KEY).as_deref());
    let root_kind = kind_in(Some(&root));
    let managed_blocks = crate::managed_settings::policy_unreadable() || tier_kinds.iter().any(|kind| matches!(kind, Kind::Off | Kind::Bad));
    let applied = |source: &str| get(source).and_then(opt_in_in);
    // `h3e.CLAUDE_CODE_EXPERIMENTAL_CODE_MODE`: the process's value once the
    // settings' env blocks were applied; the shell's value yields to them.
    let effective = ["policySettings", "flagSettings", "userSettings"]
        .into_iter()
        .find_map(applied)
        .or_else(|| opt_in_in(&root))
        .or_else(|| crate::config::launch_env_ci(KEY));
    Sources {
        flag,
        user,
        shell,
        root: root_kind,
        managed_on: tier_kinds.contains(&Kind::On),
        managed_blocks,
        effective: classify(effective.as_deref()),
    }
}

pub struct Decision {
    pub probe: Option<tokio::process::Child>,
    pub reason: Option<String>,
    pub asked_in_flag: bool,
    pub restarted_from: Option<String>,
}

fn refuse(why: &str) {
    state::settle(Settled::Refused(why.to_string()));
}

fn take_restart() -> (Option<String>, Option<String>) {
    let reason = crate::runtime_env::var(RESTART).ok();
    let from = reason.as_ref().and_then(|_| crate::runtime_env::var(RESTARTED_FROM).ok());
    crate::runtime_env::remove_var(RESTART);
    crate::runtime_env::remove_var(RESTARTED_FROM);
    (reason, from)
}

// On Unix the sandbox and JS bootstrap can overlap CLI parsing. The local
// guard owns the one pending child. process::exit skips destructors, so the
// exit callback must also be able to take it. Neither runs after handoff.
#[cfg(unix)]
static PENDING: std::sync::Mutex<Option<tokio::process::Child>> = std::sync::Mutex::new(None);

#[cfg(unix)]
pub(crate) struct EarlyProbe(());

#[cfg(unix)]
extern "C" fn discard_probe() {
    if let Some(mut child) = PENDING.lock().unwrap_or_else(|e| e.into_inner()).take() {
        let _ = child.start_kill();
        // No runtime is required on the process exit path.
        while let Ok(None) = child.try_wait() {
            std::thread::sleep(Duration::from_millis(1));
        }
    }
}

#[cfg(unix)]
impl Drop for EarlyProbe {
    fn drop(&mut self) { discard_probe(); }
}

#[cfg(unix)]
impl EarlyProbe {
    pub(crate) fn start(settings: Option<&str>, args: &[String], options: &[(String, Option<String>)]) -> Option<Self> {
        let settings = settings?;
        // Root command discovery stops at -p, so also exclude informational
        // flags appearing after it, including combined short options.
        let mut print = false;
        for arg in args.iter().take_while(|a| *a != "--") {
            match arg.as_str() {
                "-p" | "--print" => print = true,
                "--version" | "--help" => return None,
                s if s.starts_with('-') && !s.starts_with("--") => return None,
                _ => {}
            }
        }
        if !print || crate::runtime_env::var("CLAUDE_CODE_SESSION_KIND").as_deref() == Ok("bg")
            || options.iter().any(|(name, _)| matches!(name.as_str(),
                "sdk-url" | "cloud" | "agent-id" | "await-claim" | "restricted" | "tools" | "disallowedTools"
                | "disallowed-tools" | "agents-view-if-allowed" | "await-initialize" | "managed-settings"))
            || classify(crate::runtime_env::var(KEY).ok().as_deref()) == Kind::Off
            || env_on("CLAUDE_CODE_REMOTE") || env_on("CLAUDE_AGENT_SDK_MCP_NO_PREFIX")
            || env_str("ANTHROPIC_UNIX_SOCKET").is_some() || env_on("CLAUDE_CODE_ACTION")
            || env_str("CLAUDE_CODE_ENTRYPOINT").is_some_and(|v| !matches!(v.as_str(), "cli" | "sdk-cli" | "sdk-ts" | "sdk-py"))
        {
            return None;
        }
        let mut pending = PENDING.lock().ok()?;
        if pending.is_some() { return None; }
        let child = early_probe(Some(settings), true)?;
        // SAFETY: the callback has static lifetime and uses no borrowed state.
        if unsafe { libc::atexit(discard_probe) } != 0 {
            *pending = Some(child);
            drop(pending);
            discard_probe();
            return None;
        }
        *pending = Some(child);
        Some(Self(()))
    }

    pub(crate) fn take(self) -> Option<tokio::process::Child> {
        let child = PENDING.lock().unwrap_or_else(|e| e.into_inner()).take();
        child
    }
}

// Only the inline request is an early hint. No tools or session data reach
// the child before the normal source, eligibility and policy checks.
pub fn early_probe(settings: Option<&str>, print: bool) -> Option<tokio::process::Child> {
    if !print { return None; }
    let text = settings?.trim_start();
    if !text.starts_with('{') { return None; }
    let settings: Value = serde_json::from_str(text).ok()?;
    // Invalid sandbox settings can terminate startup before settle runs.
    if settings.get("sandbox").is_some() || kind_in(Some(&settings)) != Kind::On { return None; }
    super::realm::spawn_child(true).ok()
}

pub async fn settle(launch: Launch<'_>, mut probe: Option<tokio::process::Child>) -> Decision {
    let decision = decide(launch, &mut probe).await;
    if let Some(mut child) = probe {
        let _ = child.kill().await;
    }
    decision
}

async fn decide(launch: Launch<'_>, probe: &mut Option<tokio::process::Child>) -> Decision {
    let (restart, restarted_from) = take_restart();
    state::with(|core| {
        core.kept = Kept { restarted: restart.is_some(), restarted_from: restarted_from.clone(), ..Default::default() };
        core.model = None;
        core.foresee = Some(state::Foresee {
            headless: launch.headless,
            restricted: launch.restricted,
            disallowed_tools: launch.disallowed_tools.to_vec(),
            base_tools: launch.base_tools.to_vec(),
            sources: launch.sources.to_vec(),
            session_model: launch.session_model.to_string(),
            default_model: launch.default_model.to_string(),
            thin_client: launch.thin_client,
            teammate: launch.teammate,
            resuming: launch.resuming,
            worker_or_spare: launch.worker_or_spare,
        });
    });
    if crate::runtime_env::var_os(KEY).is_none() && restart.is_none() {
        state::settle(Settled::NotAsked { turned_off_in: None });
        return finish(restarted_from);
    }
    let inputs = Inputs::gather(&launch);
    state::with(|core| core.model = Some(inputs.model.clone()));
    let sources = sources_of(launch.sources);
    let (answer, asked_in) = te(&sources);
    state::with(|core| {
        if asked_in.is_some() {
            core.kept.asked_in = asked_in;
        }
    });
    let explicit = crate::runtime_env::var_os(KEY).is_some();
    let retried = restart.as_deref() == Some(RETRIED);
    if let Some(reason) = restart.as_deref().filter(|reason| *reason != RETRIED && explicit) {
        refuse(reason);
        return finish(restarted_from);
    }
    let headless = launch.headless;
    if headless && inputs.asked_by_code_tab {
        state::mark_by_code_tab();
    }
    let source = match &answer {
        Te::Asked { source } => *source,
        Te::NotAsked { turned_off_in } => {
            if headless && sources.flag == Kind::On {
                state::with(|core| core.kept.asked_in = Some("flagSettings"));
                let why = if eligibility(&inputs, false) == Some("entrypoint") {
                    "entrypoint"
                } else if *turned_off_in == Some(TurnedOff::Managed) {
                    "admin"
                } else {
                    "turned_off"
                };
                refuse(why);
            } else {
                state::settle(Settled::NotAsked { turned_off_in: *turned_off_in });
            }
            return finish(restarted_from);
        }
        Te::Refused(why) => {
            refuse(why);
            return finish(restarted_from);
        }
    };
    let checked = if let Some(child) = probe.as_mut() {
        headless && source == "flagSettings" && eligibility(&inputs, false).is_none()
            && super::realm::checked(child).await
    } else {
        false
    };
    let found = eligibility(&inputs, true);
    let refused = if headless && source != "flagSettings" && found != Some("entrypoint") && found != Some("provider") { Some("not_passed") } else { found };
    if let Some(why) = refused {
        refuse(why);
        return finish(restarted_from);
    }
    if headless {
        state::with(|core| {
            core.kept.headless_launch = Some(HeadlessLaunch { inputs: inputs.clone() });
            core.kept.policy_principal = Some(principal());
        });
        state::settle(Settled::On { source });
        let mut decision = finish(restarted_from);
        if checked { decision.probe = probe.take(); }
        return decision;
    }
    let gate_off = gate_disabled();
    if gate_off || !caveats_accepted() {
        if retried {
            refuse(if gate_off { "gate" } else { "unsaved" });
        } else {
            state::open_dialog();
        }
        return finish(restarted_from);
    }
    state::settle(Settled::On { source });
    finish(restarted_from)
}

fn finish(restarted_from: Option<String>) -> Decision {
    let reason = match state::settled() {
        Settled::Refused(why) => Some(why),
        _ => None,
    };
    let asked_in_flag = state::with(|core| core.kept.asked_in) == Some("flagSettings");
    Decision { reason, asked_in_flag, restarted_from, probe: None }
}

pub fn gate_disabled() -> bool {
    !matches!(crate::config::growthbook_feature(GATE).unwrap_or(Value::Bool(true)), Value::Bool(true))
}

fn caveats_accepted() -> bool {
    let root = crate::config::read_global_root();
    root.get("codeModeCaveatsAcceptedV1") == Some(&Value::Bool(true)) && root.get("codeModeAutoModeCaveatAcceptedV1") == Some(&Value::Bool(true))
}

fn principal() -> Principal {
    Principal { read: true, id: crate::policy_limits::principal_identity() }
}

fn principal_drift() -> Option<&'static str> {
    let kept = state::with(|core| core.kept.policy_principal.clone())?;
    if !first_party() && crate::policy_limits::principal_identity().is_empty() {
        return None;
    }
    if !kept.read {
        return Some("unread");
    }
    let now = principal();
    if now.id == kept.id { None } else { Some("changed") }
}

async fn wait_for_policy() {
    let wait = async {
        tokio::join!(
            async {
                let _ = tokio::time::timeout(OPT_IN_WAIT, crate::config::ensure_growthbook_payload()).await;
            },
            async {
                let _ = tokio::time::timeout(OPT_IN_WAIT, crate::policy_limits::await_cold_start()).await;
            },
        );
    };
    wait.await;
}

fn settings_readable() -> bool {
    !crate::managed_settings::remote_eligible() || crate::managed_settings::remote_verified() || crate::managed_settings::load_error_notice().is_none() && !crate::managed_settings::policy_unreadable()
}

fn policy_settled(first_party_now: bool) -> bool {
    (!first_party_now || crate::policy_limits::loaded()) && !crate::policy_limits::verdict_absent()
}

fn admin_blocks(per_source: &[(String, Value)]) -> bool {
    sources_of(per_source).managed_blocks
}

pub async fn recheck(check_model: bool) -> Option<&'static str> {
    wait_for_policy().await;
    let per_source = crate::config::settings_sources();
    let model = state::with(|core| core.model.clone()).unwrap_or_default();
    let now = Inputs::default().refresh(&model);
    let auth_token = env_str("ANTHROPIC_AUTH_TOKEN").is_some();
    if now.first_party && (now.credentials || (!crate::policy_limits::loaded() && auth_token)) {
        return Some("credentials");
    }
    if !settings_readable() || !policy_settled(now.first_party) {
        return Some("admin_unread");
    }
    if admin_blocks(&per_source) {
        return Some("admin");
    }
    if now.hipaa {
        return Some("compliance");
    }
    if now.provider_refused {
        return Some("provider");
    }
    if check_model && !model_allowed(&model, now.first_party) {
        return Some("model");
    }
    gate_disabled().then_some("gate")
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Step {
    None,
    Ask,
    RestartIntoMode,
    RestartWithoutMode,
}

impl Step {
    pub fn name(self) -> &'static str {
        match self {
            Step::None => "none",
            Step::Ask => "ask",
            Step::RestartIntoMode => "restart_into_mode",
            Step::RestartWithoutMode => "restart_without_mode",
        }
    }
}

async fn restart(reason: &str, session_id: &str, step: Step) -> Step {
    crate::runtime_env::set_var(RESTART, reason);
    crate::runtime_env::set_var(RESTARTED_FROM, session_id);
    let _ = tokio::time::timeout(DRAIN_BUDGET, tokio::task::yield_now()).await;
    step
}

pub async fn review_in_setup(session_id: &str) -> Step {
    let on = matches!(state::settled(), Settled::On { .. });
    if !on && !state::dialog_open() {
        return Step::None;
    }
    let verdict = recheck(true).await;
    state::with(|core| {
        core.kept.reviewed = true;
        core.kept.policy_principal = Some(principal());
    });
    if let Some(why) = verdict {
        if on {
            return restart(why, session_id, Step::RestartWithoutMode).await;
        }
        refuse(why);
        return Step::None;
    }
    if on {
        return Step::None;
    }
    if caveats_accepted() {
        restart(RETRIED, session_id, Step::RestartIntoMode).await
    } else {
        Step::Ask
    }
}

pub async fn answer_dialog(accepted: bool, session_id: &str) -> Step {
    if !state::dialog_open() || !state::with(|core| core.kept.reviewed) {
        return Step::None;
    }
    if !accepted {
        refuse("declined");
        return Step::None;
    }
    let saved = crate::config::transact_global(|root| {
        let object = root.as_object_mut().ok_or_else(|| anyhow::anyhow!("global config is not an object"))?;
        object.insert("codeModeCaveatsAcceptedV1".into(), json!(true));
        object.insert("codeModeAutoModeCaveatAcceptedV1".into(), json!(true));
        Ok(())
    })
    .is_ok();
    if !saved {
        refuse("unsaved");
        return Step::None;
    }
    let managed = crate::managed_settings::remote_session_raw().is_some_and(|doc| !doc.is_empty())
        || crate::managed_settings::resolve().is_some_and(|doc| !doc.is_empty());
    if managed && !first_party() {
        refuse("next_launch");
        return Step::None;
    }
    restart(RETRIED, session_id, Step::RestartIntoMode).await
}

pub async fn close_after_setup(session_id: &str) -> Step {
    let settled = state::settled();
    if !matches!(settled, Settled::On { .. }) {
        if state::dialog_open() {
            refuse("no_setup");
        } else {
            state::settle(Settled::NotAsked { turned_off_in: None });
        }
        return Step::None;
    }
    let drift = principal_drift();
    let model = state::with(|core| core.model.clone()).unwrap_or_default();
    let per_source = crate::config::settings_sources();
    let tiers = tier_envs(&per_source);
    let first_party_now = first_party();
    let why = if !state::with(|core| core.kept.reviewed) {
        Some("no_setup")
    } else if !settings_readable() || !policy_settled(first_party_now) || drift == Some("unread") {
        Some("admin_unread")
    } else if drift == Some("changed") {
        Some("credential_changed")
    } else if admin_blocks(&per_source) {
        Some("admin")
    } else if hipaa() {
        Some("compliance")
    } else if identity_refused(&tiers) || provider_blocked(&tiers) {
        Some("provider")
    } else if !model_allowed(&model, first_party_now) {
        Some("model")
    } else {
        None
    };
    match why {
        Some(why) => restart(why, session_id, Step::RestartWithoutMode).await,
        None => {
            state::with(|core| core.kept.signed_in_as = Some(account()));
            state::with(|core| core.veto = Some(Veto::Provider));
            Step::None
        }
    }
}

fn account() -> Account {
    let root = crate::config::read_global_root();
    let field = |name: &str| root.pointer(&format!("/oauthAccount/{name}")).and_then(Value::as_str).map(str::to_string);
    Account { account_uuid: field("accountUuid"), organization_uuid: field("organizationUuid"), subscription_type: None, rate_limit_tier: None }
}

pub fn restart_blocker() -> Option<String> {
    (crate::runtime_env::var("CLAUDE_CODE_SESSION_KIND").as_deref() == Ok("bg"))
        .then(|| "a background session cannot restart itself (sign in from a session started directly with `mikmik`)".to_string())
}

pub fn signed_in_as_when_kept() -> bool {
    let Some(kept) = state::with(|core| core.kept.signed_in_as.clone()) else { return false };
    kept == account()
}

pub async fn confirm_headless() -> Option<String> {
    let launch = state::with(|core| core.kept.headless_launch.take())?;
    let model = state::with(|core| core.model.clone()).unwrap_or_default();
    let first = recheck(false).await;
    let drift = principal_drift();
    let now = launch.inputs.refresh(&model);
    let why = eligibility(&now, false).or(first).or(match drift {
        Some("unread") => Some("admin_unread"),
        Some("changed") => Some("credential_changed"),
        _ => None,
    });
    match why {
        Some(why) => {
            state::withdraw(why);
            Some(why.to_string())
        }
        None => {
            state::with(|core| core.veto = Some(Veto::Headless { first_party_at_start: first_party() }));
            None
        }
    }
}

pub fn withdraw_once_model_known(model: &str) -> Option<String> {
    state::with(|core| core.model = Some(model.to_string()));
    let veto = state::with(|core| core.veto.take())?;
    let why = late_veto(veto).or_else(|| (!model_allowed(model, first_party())).then_some("model"));
    why.map(|why| {
        state::withdraw(why);
        why.to_string()
    })
}

fn late_veto(veto: Veto) -> Option<&'static str> {
    let per_source = crate::config::settings_sources();
    let tiers = tier_envs(&per_source);
    match veto {
        Veto::Provider => (provider_blocked(&tiers)).then_some("provider"),
        Veto::Headless { first_party_at_start } => {
            if admin_blocks(&per_source) {
                Some("admin")
            } else if hipaa() {
                Some("compliance")
            } else if identity_refused(&tiers) || provider_blocked(&tiers) {
                Some("provider")
            } else if !first_party_at_start && first_party() {
                Some("provider_moved")
            } else {
                None
            }
        }
    }
}

pub fn veto_message() -> Option<String> {
    let veto = state::with(|core| core.veto)?;
    let why = late_veto(veto)?;
    Some(super::text::vetoed(why, desktop_host(), state::marked_by_code_tab()))
}

pub enum Foreseen {
    Unknown,
    Allowed,
    Refused(&'static str),
}

pub fn foreseen() -> Foreseen {
    let Some(launch) = state::with(|core| core.foresee.clone()) else { return Foreseen::Unknown };
    if state::with(|core| core.settled.is_none()) {
        return Foreseen::Unknown;
    }
    let resolve = |model: &str| model.to_string();
    let launch = Launch {
        headless: launch.headless,
        restricted: launch.restricted,
        disallowed_tools: &launch.disallowed_tools,
        base_tools: &launch.base_tools,
        sources: &launch.sources,
        cli_model: None,
        session_model: &launch.session_model,
        default_model: &launch.default_model,
        resolve_model: &resolve,
        thin_client: launch.thin_client,
        teammate: launch.teammate,
        resuming: launch.resuming,
        worker_or_spare: launch.worker_or_spare,
    };
    match refusal_foreseen(&Inputs::gather(&launch)) {
        Some(why) => Foreseen::Refused(why),
        None => Foreseen::Allowed,
    }
}

pub fn refusal_foreseen(inputs: &Inputs) -> Option<&'static str> {
    if sources_of(&crate::config::settings_sources()).managed_blocks {
        return Some("admin");
    }
    if !inputs.headless && sources_of(&[]).managed_on && sources_of(&[]).shell == Kind::On {
        return Some("own_settings");
    }
    if let Some(why) = eligibility(inputs, false) {
        return Some(why);
    }
    gate_disabled().then_some("gate")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sources(flag: Kind, user: Kind, shell: Kind) -> Sources {
        Sources { flag, user, shell, root: Kind::Unset, managed_on: false, managed_blocks: false, effective: Kind::On }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn explicit_exit_reaps_early_probe() {
        if crate::runtime_env::var_os("__TEST_PROBE_EXIT").is_none() {
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "code_mode::startup::tests::explicit_exit_reaps_early_probe"])
                .env_clear().env("__TEST_PROBE_EXIT", "1").status().unwrap();
            assert_eq!(status.code(), Some(17));
            return;
        }
        static PID: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);
        extern "C" fn verify() {
            let pid = PID.load(std::sync::atomic::Ordering::Relaxed);
            // SAFETY: wait only on the probe this isolated test process started.
            if unsafe { libc::waitpid(pid, std::ptr::null_mut(), libc::WNOHANG) } != -1
                || std::io::Error::last_os_error().raw_os_error() != Some(libc::ECHILD)
            {
                unsafe { libc::_exit(18); }
            }
        }
        // Exit handlers run in reverse registration order.
        assert_eq!(unsafe { libc::atexit(verify) }, 0);
        let settings = json!({"env": { (KEY): "1" }}).to_string();
        for flag in ["--help", "--version", "-h", "-v"] {
            assert!(EarlyProbe::start(Some(&settings), &["-p".into(), flag.into()], &[]).is_none());
        }
        let _guard = EarlyProbe::start(Some(&settings), &["-p".into()], &[]).unwrap();
        PID.store(PENDING.lock().unwrap().as_ref().unwrap().id().unwrap() as i32, std::sync::atomic::Ordering::Relaxed);
        std::process::exit(17);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn off_after_early_probe_discards_and_reaps_it() {
        // Isolate the launch environment and global decision from other tests.
        if crate::runtime_env::var_os("__TEST_PROBE_OFF").is_none() {
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "code_mode::startup::tests::off_after_early_probe_discards_and_reaps_it"])
                .env_clear()
                .env("__TEST_PROBE_OFF", "1")
                .env(KEY, "0")
                .status().unwrap();
            assert!(status.success());
            return;
        }
        let settings = json!({"env": { (KEY): "1" }});
        let probe = early_probe(Some(&settings.to_string()), true).unwrap();
        let pid = probe.id().unwrap() as libc::pid_t;
        let sources = [("flagSettings".to_owned(), settings)];
        let decision = settle(Launch {
            headless: true, restricted: false, disallowed_tools: &[], base_tools: &[],
            sources: &sources, cli_model: None, session_model: "haiku", default_model: "haiku",
            resolve_model: &str::to_owned, thin_client: false, teammate: false,
            resuming: false, worker_or_spare: false,
        }, Some(probe)).await;
        assert!(decision.probe.is_none());
        assert!(!state::accepted());
        // SAFETY: wait only for our own child, without writing an exit status.
        assert_eq!(unsafe { libc::waitpid(pid, std::ptr::null_mut(), libc::WNOHANG) }, -1);
        assert_eq!(std::io::Error::last_os_error().raw_os_error(), Some(libc::ECHILD));
    }

    #[test]
    fn classifier() {
        assert_eq!(classify(None), Kind::Unset);
        assert_eq!(classify(Some("  ")), Kind::Off);
        assert_eq!(classify(Some("No")), Kind::Off);
        assert_eq!(classify(Some(" TRUE ")), Kind::On);
        assert_eq!(classify(Some("2")), Kind::Bad);
    }

    #[test]
    fn settings_env_lookup_is_case_insensitive_and_stringifies() {
        let doc = json!({"env": {"claude_code_experimental_code_mode": 1}});
        assert_eq!(opt_in_in(&doc).as_deref(), Some("1"));
        assert_eq!(kind_in(Some(&doc)), Kind::On);
        assert_eq!(kind_in(Some(&json!({"env": {KEY: null}}))), Kind::Bad);
        assert_eq!(kind_in(Some(&json!({"env": "x"}))), Kind::Unset);
    }

    #[test]
    fn shell_off_wins_and_names_where_it_came_from() {
        let mut s = sources(Kind::On, Kind::Unset, Kind::Off);
        assert_eq!(te(&s).0, Te::NotAsked { turned_off_in: Some(TurnedOff::Shell) });
        s.managed_blocks = true;
        assert_eq!(te(&s).0, Te::NotAsked { turned_off_in: Some(TurnedOff::Managed) });
        assert_eq!(te(&sources(Kind::Off, Kind::On, Kind::Unset)).0, Te::NotAsked { turned_off_in: Some(TurnedOff::Settings) });
        let mut root_off = sources(Kind::On, Kind::Unset, Kind::Unset);
        root_off.root = Kind::Off;
        assert_eq!(te(&root_off).0, Te::NotAsked { turned_off_in: Some(TurnedOff::Settings) });
    }

    #[test]
    fn sources_are_taken_in_priority_order() {
        assert_eq!(te(&sources(Kind::On, Kind::On, Kind::On)), (Te::Asked { source: "flagSettings" }, Some("flagSettings")));
        assert_eq!(te(&sources(Kind::Unset, Kind::On, Kind::On)).1, Some("userSettings"));
        assert_eq!(te(&sources(Kind::Unset, Kind::Unset, Kind::On)), (Te::Asked { source: "shell" }, Some("shell")));
        assert_eq!(te(&sources(Kind::Unset, Kind::Unset, Kind::Unset)), (Te::NotAsked { turned_off_in: None }, None));
    }

    #[test]
    fn a_shell_value_does_not_count_when_another_file_also_sets_it() {
        let mut s = sources(Kind::Unset, Kind::Unset, Kind::On);
        s.root = Kind::On;
        assert_eq!(te(&s), (Te::Refused("own_settings"), Some("shell")));
        let mut managed = sources(Kind::Unset, Kind::Unset, Kind::On);
        managed.managed_on = true;
        assert_eq!(te(&managed).0, Te::Refused("own_settings"));
        let mut user = sources(Kind::Unset, Kind::On, Kind::On);
        user.root = Kind::On;
        assert_eq!(te(&user).0, Te::Asked { source: "userSettings" });
    }

    #[test]
    fn managed_settings_refuse_or_silence() {
        let mut s = sources(Kind::On, Kind::Unset, Kind::Unset);
        s.managed_blocks = true;
        assert_eq!(te(&s).0, Te::Refused("admin"));
        let mut quiet = sources(Kind::Unset, Kind::Unset, Kind::Unset);
        quiet.managed_blocks = true;
        assert_eq!(te(&quiet).0, Te::NotAsked { turned_off_in: Some(TurnedOff::Managed) });
    }

    #[test]
    fn bad_values_refuse_and_an_unapplied_value_is_not_asked() {
        assert_eq!(te(&sources(Kind::Bad, Kind::Unset, Kind::Unset)).0, Te::Refused("bad_value"));
        let mut s = sources(Kind::On, Kind::Unset, Kind::Unset);
        s.effective = Kind::Bad;
        assert_eq!(te(&s).0, Te::Refused("bad_value"));
        s.effective = Kind::Unset;
        assert_eq!(te(&s).0, Te::NotAsked { turned_off_in: Some(TurnedOff::Settings) });
    }

    #[test]
    fn models() {
        let v = |id: &str| parse_model(id).map(|m| (m.family, m.major, m.minor, m.trailer));
        assert_eq!(v("claude-sonnet-5-5"), Some(("sonnet".into(), 5, Some(5), false)));
        assert_eq!(v("claude-opus-4-1-20250805"), Some(("opus".into(), 4, Some(1), false)));
        assert_eq!(v("us.anthropic.claude-sonnet-5-5-v1:0"), Some(("sonnet".into(), 5, Some(5), false)));
        assert_eq!(v("claude-sonnet-5-5-experimental").map(|m| m.3), Some(true));
        assert_eq!(v("sonnet"), None);
        assert!(accepted_model(&["claude-sonnet-5-5"]));
        assert!(accepted_model(&["claude-opus-6"]));
        assert!(!accepted_model(&["claude-sonnet-5-4"]));
        assert!(!accepted_model(&["claude-haiku-4-5"]));
        assert!(accepted_model(&["claude-fable-5-2"]));
        assert!(!accepted_model(&["claude-fable-5-1"]));
        assert!(model_allowed("my-llama", false));
        assert!(!model_allowed("my-llama", true));
        assert!(!model_allowed("claude-haiku-4-5", false));
    }

    fn ready() -> Inputs {
        Inputs { model: "claude-sonnet-5-5".into(), entrypoint: Some("cli".into()), first_party: true, direct_first_party: true, ..Default::default() }
    }

    #[test]
    fn checks_run_in_the_reference_order() {
        let mut i = ready();
        assert_eq!(eligibility(&i, true), Some("engine"));
        assert_eq!(eligibility(&i, false), None.or(if state::with(|c| c.engine_checked) { Some("engine") } else { None }));
        i.remote_env = true;
        i.model = "claude-haiku-4-5".into();
        assert_eq!(eligibility(&i, true), Some("entrypoint"));
        i.remote_env = false;
        i.background_job = true;
        assert_eq!(eligibility(&i, true), Some("unattended"));
        i.resuming = true;
        assert_ne!(eligibility(&i, true), Some("unattended"));
        i.background_job = false;
        i.resuming = false;
        i.demo = true;
        assert_eq!(eligibility(&i, true), Some("no_setup"));
        i.demo = false;
        i.tools_leave_out = true;
        assert_eq!(eligibility(&i, true), Some("tools"));
    }

    #[test]
    fn a_team_lead_or_a_mod_hooked_session_still_starts_in_code_mode_unless_an_admin_blocks_it() {
        let lead = ready();
        assert!(matches!(eligibility(&lead, false), None | Some("engine")));
        let mut teammate = ready();
        teammate.teammate = true;
        assert_eq!(eligibility(&teammate, false), Some("unattended"));
        teammate.resuming = true;
        assert_eq!(eligibility(&teammate, false), Some("unattended"));
        let mut blocked = sources(Kind::Unset, Kind::On, Kind::Unset);
        blocked.managed_blocks = true;
        assert_eq!(te(&blocked).0, Te::Refused("admin"));
        assert_eq!(te(&sources(Kind::Unset, Kind::On, Kind::Unset)).0, Te::Asked { source: "userSettings" });
    }

    #[test]
    fn entrypoints() {
        let mut i = ready();
        i.remote_env = false;
        i.entrypoint = Some("claude-vscode".into());
        assert_eq!(eligibility(&i, false), Some("entrypoint"));
        i.headless = true;
        i.entrypoint = Some("sdk-ts".into());
        assert_ne!(eligibility(&i, false), Some("entrypoint"));
        i.asked_by_code_tab = true;
        assert_eq!(eligibility(&i, false), Some("entrypoint"));
        i.flag_override = true;
        assert_ne!(eligibility(&i, false), Some("entrypoint"));
        i.unix_socket = true;
        assert_eq!(eligibility(&i, false), Some("entrypoint"));
    }

    #[test]
    fn tool_options() {
        let strings = |items: &[&str]| items.iter().map(|item| item.to_string()).collect::<Vec<_>>();
        let leaves = |restricted, disallowed: &[&str], base: &[&str], headless| tool_options_leave_repl_out(restricted, &strings(disallowed), &strings(base), headless, &[]);
        assert!(leaves(true, &[], &[], false));
        assert!(leaves(false, &["REPL"], &[], false));
        assert!(leaves(false, &["Eval"], &[], false));
        assert!(leaves(false, &["Bash,R*"], &[], false));
        assert!(!leaves(false, &["REPL(npm *)"], &[], false));
        assert!(leaves(false, &["REPL(*)"], &[], false));
        assert!(leaves(false, &[], &["Read"], false));
        assert!(!leaves(false, &[], &["Read", "REPL"], false));
        assert!(!leaves(false, &[], &["default"], false));
        assert!(!leaves(false, &[], &["Read"], true));
        assert!(leaves(false, &[], &["default", "!REPL"], false));
        assert!(leaves(false, &[], &["preset:default", "!REPL"], false));
        assert!(!leaves(false, &[], &["preset:default", "!Bash"], false));
        let deny = vec![("userSettings".to_string(), json!({"permissions": {"deny": ["REPL"]}}))];
        assert!(tool_options_leave_repl_out(false, &[], &[], false, &deny));
    }

    #[test]
    fn cloud_providers_are_gated_by_their_routes() {
        let own = |provider: &str, name: &str, value: &str| {
            let value = value.to_string();
            let name = name.to_string();
            provider_rerouted(provider, &move |asked| (asked == name).then(|| value.clone()))
        };
        assert!(!own("bedrock", "ANTHROPIC_BEDROCK_BASE_URL", "https://bedrock-runtime.us-east-1.amazonaws.com"));
        assert!(own("bedrock", "ANTHROPIC_BEDROCK_BASE_URL", "https://gateway.example.com"));
        assert!(own("bedrock", "ANTHROPIC_BEDROCK_BASE_URL", "http://bedrock-runtime.us-east-1.amazonaws.com"));
        assert!(!own("vertex", "ANTHROPIC_VERTEX_BASE_URL", "https://us-east5-aiplatform.googleapis.com"));
        assert!(own("foundry", "ANTHROPIC_FOUNDRY_RESOURCE", "evil.example"));
        assert!(!own("foundry", "ANTHROPIC_FOUNDRY_RESOURCE", "my-resource"));
    }

    #[test]
    fn api_addresses() {
        assert!(own_api("https://api.anthropic.com"));
        assert!(own_api("https://api.anthropic.com/v1"));
        assert!(!own_api("https://api.anthropic.com:8443"));
        assert!(!own_api("http://127.0.0.1:9"));
        assert!(own_api_host("https://api.anthropic.com./x"));
    }

    #[test]
    fn startup_banner_follows_the_settled_mode_after_restart() {
        let _only = state::TEST_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        state::reset();
        state::settle(Settled::NotAsked { turned_off_in: Some(TurnedOff::Shell) });
        assert_eq!(crate::code_mode::banner(), None);

        state::reset();
        state::with(|core| core.kept.restarted = true);
        state::settle(Settled::On { source: "shell" });
        assert_eq!(crate::code_mode::banner().as_deref(), Some("Code Mode (experimental) is on"));
        assert!(state::withdraw("gate"));
        assert_eq!(crate::code_mode::banner(), Some(crate::code_mode::refusal("gate")));
        state::reset();
    }

    #[test]
    fn state_withdraws_only_what_is_on() {
        let _only = state::TEST_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        state::reset();
        assert!(!state::withdraw("provider"));
        state::settle(Settled::On { source: "shell" });
        state::settle(Settled::Refused("gate".into()));
        assert_eq!(state::settled(), Settled::On { source: "shell" });
        assert!(state::withdraw("provider"));
        assert_eq!(state::settled(), Settled::Refused("provider".into()));
        assert!(!state::accepted());
        state::reset();
    }
}
