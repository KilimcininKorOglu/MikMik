use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::LazyLock;

use regex::Regex;
use serde_json::Value;

use crate::policy_helpers::{
    bundler_credential, credential, option_value, proxy_or_git_config, registry_credential, scrub_requested, secret_name,
    CREDENTIAL_VARS,
};
use crate::skills::{debug_log_at, debug_log_line};

use super::{decode_uri_component, js_regex, mark_punycode, punycode_wildcard, PUNYCODE, WILDCARD};

const DESCRIPTOR_VARS: [&str; 5] = [
    "CLAUDE_CODE_OAUTH_TOKEN_FILE_DESCRIPTOR",
    "CLAUDE_CODE_GATEWAY_TOKEN_FILE_DESCRIPTOR",
    "CLAUDE_CODE_API_KEY_FILE_DESCRIPTOR",
    "CLAUDE_CODE_WEBSOCKET_AUTH_FILE_DESCRIPTOR",
    "CCR_AGENT_PROXY_TOKEN_FILE_DESCRIPTOR",
];

const OWN_TOKENS: [&str; 13] = [
    "MIKMIK_RELAY_TOKEN",
    "CLAUDE_CODE_ARTIFACTS_API_TOKEN",
    "CLAUDE_CODE_SLACK_TAG_TOKEN",
    "CLAUDE_CODE_HFI_BEARER_TOKEN",
    "CLAUDE_BRIDGE_OAUTH_TOKEN",
    "CLAUDE_TRUSTED_DEVICE_TOKEN",
    "AGENT_PROXY_AUTH_TOKEN",
    "CLAUDE_CODE_MCP_SERVE_AUTH_TOKEN",
    "CLAUDE_BG_AUTH_SNAPSHOT_PATH",
    "CLAUDE_BG_SOCKET_TOKENS_PATH",
    "CLAUDE_BG_RV_AUTH",
    "CLAUDE_BG_PTY_AUTH",
    "CLAUDE_BG_CLAIM_AUTH",
];

const SESSION_VARS: [&str; 15] = [
    "CLAUDE_CODE_SUBSCRIPTION_TYPE",
    "CLAUDE_CODE_RATE_LIMIT_TIER",
    "CLAUDE_CODE_PLUGIN_ATTRIBUTION",
    "CLAUDE_CODE_SKILL_ATTRIBUTION",
    "CLAUDE_CODE_BRIDGE_CHILD_AUTO_DEFAULT",
    "CLAUDE_CODE_BRIDGE_CHILD_ARTIFACT",
    "CLAUDE_CODE_BRIDGE_CHILD_MACHINE_SETTINGS",
    "CLAUDE_CODE_BRIDGE_CHILD_PROJECTS_ENTRYPOINT",
    "CLAUDE_CODE_CONFIG_PROBE",
    "CLAUDE_CODE_HOST_PROMPT_SUPERSEDES_RECORD",
    "CLAUDE_CODE_MCP_SERVE_SETTINGS",
    "CLAUDE_CODE_MCP_SERVE_ENABLED_PLUGINS",
    "CLAUDE_CODE_REMOTE_TOOLS_FORWARD",
    "CLAUDE_CODE_MCP_SERVE_WORKSPACE_ROOT",
    "CLAUDE_CODE_SESSION_KIND",
];

const BACKGROUND_VARS: [&str; 20] = [
    "CLAUDE_BG_SOURCE",
    "CLAUDE_BG_ISOLATION",
    "CLAUDE_BG_BACKEND",
    "CLAUDE_CODE_SESSION_NAME",
    "CLAUDE_CODE_RESUME_INTERRUPTED_TURN",
    "CLAUDE_CODE_RESUME_INTERRUPTED_TURN_MAX_AGE_MS",
    "CLAUDE_CODE_RESUME_PROMPT",
    "CLAUDE_CODE_RESUME_SHOWS_CUT_OFF_CALLS",
    "CLAUDE_CODE_RESUME_REASON",
    "CLAUDE_CODE_RESUME_SOURCE_ALIVE",
    "CLAUDE_BG_POST_CLEAR_RESPAWN",
    "CLAUDE_BG_SESSION_PERMISSION_RULES",
    "CLAUDE_BG_MEMORY_TOGGLED_OFF",
    "CLAUDE_BG_AUTO_MEMORY_OFF",
    "CLAUDE_BG_WORKSPACE_TRUSTED",
    "CLAUDE_BG_CARRIED_PROMPTS_SHA256",
    "CLAUDE_BG_GATEWAY_WITHHELD",
    "CLAUDE_CODE_RELAUNCH_HOME_TRUST",
    "CLAUDE_BG_DISPATCHER_SUBSCRIPTION_TYPE",
    "CLAUDE_BG_DISPATCHER_RATE_LIMIT_TIER",
];

const NEVER_EXPANDED: [&str; 9] = [
    "CLAUDE_CODE_OAUTH_REFRESH_TOKEN",
    "CLAUDE_SESSION_INGRESS_TOKEN_FILE",
    "CLAUDE_CODE_HOST_CREDS_FILE",
    "CLAUDE_CODE_MESSAGING_TOKEN",
    "MCP_CLIENT_SECRET",
    "MCP_XAA_IDP_CLIENT_SECRET",
    "ENVIRONMENT_SERVICE_KEY",
    "SELF_HOSTED_RUNNER_POOL_SECRET",
    "SELF_HOSTED_RUNNER_ENVIRONMENT_SECRET",
];

const REMOTE_SINK_VARS: [&str; 28] = [
    "AWS_CONTAINER_AUTHORIZATION_TOKEN",
    "ANTHROPIC_IDENTITY_TOKEN",
    "CLOUDSDK_AUTH_ACCESS_TOKEN",
    "GOOGLE_OAUTH_ACCESS_TOKEN",
    "AZURE_CLIENT_CERTIFICATE_PASSWORD",
    "AZURE_PASSWORD",
    "CLAUDE_CODE_CLIENT_KEY_PASSPHRASE",
    "CLAUDE_CODE_CLIENT_KEY",
    "CLAUDE_CODE_CLIENT_CERT",
    "HTTPS_PROXY",
    "HTTP_PROXY",
    "ALL_PROXY",
    "https_proxy",
    "http_proxy",
    "all_proxy",
    "CARGO_REGISTRY_TOKEN",
    "NPM_TOKEN",
    "CODEARTIFACT_AUTH_TOKEN",
    "PIP_INDEX_URL",
    "PIP_EXTRA_INDEX_URL",
    "UV_INDEX_URL",
    "UV_EXTRA_INDEX_URL",
    "UV_DEFAULT_INDEX",
    "UV_INDEX",
    "GOPROXY",
    "GOAUTH",
    "PYPI_TOKEN",
    "TWINE_PASSWORD",
];

const HOSTED_TOKENS: [&str; 5] = ["GH_ENTERPRISE_TOKEN", "GITHUB_ENTERPRISE_TOKEN", "HF_TOKEN", "HUGGING_FACE_HUB_TOKEN", "HUGGINGFACEHUB_API_TOKEN"];

const HIPAA_VARS: [&str; 14] = [
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_AUTH_TOKEN",
    "ANTHROPIC_CUSTOM_HEADERS",
    "CLAUDE_CODE_OAUTH_TOKEN",
    "CLAUDE_CODE_OAUTH_REFRESH_TOKEN",
    "CLAUDE_CODE_ARTIFACTS_API_TOKEN",
    "CLAUDE_CODE_MEMORY_API_TOKEN",
    "CLAUDE_CODE_SLACK_TAG_TOKEN",
    "ANTHROPIC_FOUNDRY_API_KEY",
    "ANTHROPIC_FOUNDRY_AUTH_TOKEN",
    "ANTHROPIC_AWS_API_KEY",
    "ANTHROPIC_IDENTITY_TOKEN",
    "ANTHROPIC_IDENTITY_TOKEN_FILE",
    "ALL_INPUTS",
];

const PROVIDER_CREDENTIALS: [&str; 7] = [
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_AUTH_TOKEN",
    "CLAUDE_CODE_OAUTH_TOKEN",
    "AWS_BEARER_TOKEN_BEDROCK",
    "ANTHROPIC_FOUNDRY_API_KEY",
    "ANTHROPIC_FOUNDRY_AUTH_TOKEN",
    "ANTHROPIC_AWS_API_KEY",
];
const AWS_KEYS: [&str; 3] = ["AWS_ACCESS_KEY_ID", "AWS_SECRET_ACCESS_KEY", "AWS_SESSION_TOKEN"];
const CLOUD_IDENTITY: [&str; 5] = ["AWS_PROFILE", "AWS_CONFIG_FILE", "AWS_SHARED_CREDENTIALS_FILE", "GOOGLE_APPLICATION_CREDENTIALS", "GOOGLE_CLOUD_PROJECT"];
const AWS_SELECTORS: [&str; 3] = ["CLAUDE_CODE_USE_BEDROCK", "CLAUDE_CODE_USE_ANTHROPIC_AWS", "CLAUDE_CODE_USE_MANTLE"];
const AWS_BEARERS: [&str; 2] = ["AWS_BEARER_TOKEN_BEDROCK", "ANTHROPIC_AWS_API_KEY"];
const HOST_ROUTING: [&str; 3] = ["ANTHROPIC_UNIX_SOCKET", "CLAUDE_CODE_PROVIDER_MANAGED_BY_HOST", "CLAUDE_CODE_HOST_AUTH_ENV_VAR"];
const PROVIDER_SELECTORS: [&str; 14] = [
    "CLAUDE_CODE_USE_BEDROCK",
    "CLAUDE_CODE_USE_VERTEX",
    "CLAUDE_CODE_USE_FOUNDRY",
    "CLAUDE_CODE_USE_ANTHROPIC_AWS",
    "CLAUDE_CODE_USE_ANTHROPIC_GOOGLE_CLOUD",
    "CLAUDE_CODE_USE_MANTLE",
    "CLAUDE_CODE_USE_GATEWAY",
    "ANTHROPIC_FOUNDRY_RESOURCE",
    "ANTHROPIC_VERTEX_PROJECT_ID",
    "ANTHROPIC_AWS_WORKSPACE_ID",
    "ANTHROPIC_GOOGLE_CLOUD_PROJECT",
    "ANTHROPIC_GOOGLE_CLOUD_LOCATION",
    "ANTHROPIC_GOOGLE_CLOUD_WORKSPACE_ID",
    "CLOUD_ML_REGION",
];

const MEMORY_API_VARS: [&str; 2] = ["CLAUDE_CODE_MEMORY_API_BASE_URL", "CLAUDE_CODE_MEMORY_API_TOKEN"];

const ENDPOINT_VARS: [&str; 15] = [
    "ANTHROPIC_BASE_URL",
    "_CLAUDE_CODE_ASSUME_FIRST_PARTY_BASE_URL",
    "ANTHROPIC_BEDROCK_BASE_URL",
    "ANTHROPIC_VERTEX_BASE_URL",
    "ANTHROPIC_FOUNDRY_BASE_URL",
    "ANTHROPIC_AWS_BASE_URL",
    "ANTHROPIC_GOOGLE_CLOUD_BASE_URL",
    "ANTHROPIC_BEDROCK_MANTLE_BASE_URL",
    "CLAUDE_CODE_ARTIFACTS_API_BASE_URL",
    "CLAUDE_CODE_ARTIFACT_ASSET_BASE_URL",
    "CLAUDE_CODE_ARTIFACT_LIVE_BASE_URL",
    "CLAUDE_CODE_ARTIFACT_SYNC_BASE_URL",
    "CLAUDE_CODE_ARTIFACT_VIEWER_BASE_URL",
    "CLAUDE_CODE_MEMORY_API_BASE_URL",
    "CLAUDE_CODE_API_BASE_URL",
];

const GITHUB_TOKENS: [&str; 4] = ["GITHUB_TOKEN", "GH_TOKEN", "GH_ENTERPRISE_TOKEN", "GITHUB_ENTERPRISE_TOKEN"];

const NOT_SECRETS: [&str; 9] = [
    "CLAUDE_CODE_CLIENT_KEY",
    "CLAUDE_CODE_API_KEY_HELPER_TTL_MS",
    "CLAUDE_CODE_PROXY_AUTH_HELPER_TTL_MS",
    "CLAUDE_CODE_ENABLE_PROXY_AUTH_HELPER",
    "CLAUDE_CODE_AUTH_FAIL_EXIT_MS",
    "CLAUDE_CODE_ENABLE_TOKEN_USAGE_ATTACHMENT",
    "CLAUDE_CODE_IDLE_TOKEN_THRESHOLD",
    "CLAUDE_CODE_RESUME_TOKEN_THRESHOLD",
    "CLAUDE_CODE_ARG_KEY_SHAPE",
];

const PLACEHOLDER: &str = "ssh-placeholder";

fn with_input<'a>(names: &'a [&'a str]) -> impl Iterator<Item = String> + 'a {
    names.iter().flat_map(|name| [name.to_uppercase(), format!("INPUT_{}", name.to_uppercase())])
}

static NEVER_EXPANDED_SET: LazyLock<HashSet<String>> = LazyLock::new(|| with_input(&NEVER_EXPANDED).collect());

static REMOTE_SINK_SET: LazyLock<HashSet<String>> = LazyLock::new(|| {
    with_input(CREDENTIAL_VARS)
        .filter(|name| !HOSTED_TOKENS.contains(&name.strip_prefix("INPUT_").unwrap_or(name)))
        .chain(with_input(&REMOTE_SINK_VARS))
        .collect()
});

static ENDPOINT_SET: LazyLock<HashSet<String>> = LazyLock::new(|| with_input(&ENDPOINT_VARS).collect());

fn truthy(value: Option<&str>) -> bool {
    value.is_some_and(|value| matches!(value.trim().to_lowercase().as_str(), "1" | "true" | "yes" | "on"))
}

fn falsy(value: Option<&str>) -> bool {
    value.is_some_and(|value| matches!(value.trim().to_lowercase().as_str(), "0" | "false" | "no" | "off"))
}

fn env(name: &str) -> Option<String> {
    crate::runtime_env::var(name).ok()
}

fn own_endpoint(upper: &str) -> bool {
    let name = upper.strip_prefix("INPUT_").unwrap_or(upper);
    (name.starts_with("CLAUDE_CODE_ARTIFACT") && name.ends_with("_BASE_URL"))
        || MEMORY_API_VARS.contains(&name)
        || name.starts_with("OTEL_")
        || name == "CLAUDE_CODE_OTEL_DIAG_STDERR"
}

static SCRUB_ENABLED: LazyLock<bool> = LazyLock::new(|| truthy(env("CLAUDE_CODE_SUBPROCESS_ENV_SCRUB").as_deref()));

fn values_judged() -> bool {
    if *SCRUB_ENABLED {
        return true;
    }
    if falsy(env("CLAUDE_CODE_SUBPROCESS_ENV_SCRUB").as_deref()) {
        return false;
    }
    env("CLAUDE_CODE_ENTRYPOINT").as_deref() == Some("local-agent")
}

fn credential_value(name: &str, value: &str) -> bool {
    match option_value(name, value) {
        Some(kept) => kept != value,
        None => credential(value),
    }
}

fn secret_named(name: &str) -> bool {
    static SKIP_AUTH: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^CLAUDE_CODE_SKIP_[A-Z0-9_]+_AUTH$").expect("static regex"));
    let upper = name.to_uppercase();
    !proxy_or_git_config(name)
        && secret_name(name)
        && !GITHUB_TOKENS.contains(&upper.as_str())
        && !(NOT_SECRETS.contains(&upper.as_str()) || SKIP_AUTH.is_match(&upper))
}

fn judged_secret(name: &str, value: Option<&str>) -> bool {
    if !values_judged() {
        return false;
    }
    value.is_some_and(|value| !proxy_or_git_config(name) && credential_value(name, value)) || (scrub_requested() && secret_named(name))
}

fn remote_secret(upper: &str) -> bool {
    static GIT_CONFIG: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^GIT_CONFIG_(?:PARAMETERS|(?:KEY|VALUE)_[0-9]+)$").expect("static regex"));
    static CARGO: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^CARGO_REGISTRIES_[A-Z0-9_]+_TOKEN$").expect("static regex"));
    let name = upper.strip_prefix("INPUT_").unwrap_or(upper);
    own_endpoint(upper) || GIT_CONFIG.is_match(name) || CARGO.is_match(name) || registry_credential(name) || bundler_credential(name)
}

fn endpoint_secret(upper: &str, value: Option<&str>) -> bool {
    value.is_some_and(|value| ENDPOINT_SET.contains(upper) && credential(value))
}

fn wildcard_value(value: &str) -> bool {
    let star = |text: &str| text.contains(['*', '\u{FE61}', '\u{FF0A}']);
    if star(value) || value.to_ascii_lowercase().contains("%2a") {
        return true;
    }
    value.contains('%') && decode_uri_component(value).is_ok_and(|decoded| star(&decoded))
}

fn byoc() -> bool {
    truthy(env("CLAUDE_CODE_REMOTE").as_deref()) && env("CLAUDE_CODE_ENVIRONMENT_KIND").as_deref() == Some("byoc")
}

pub(super) fn self_hosted_review() -> bool {
    byoc()
        && env("CLAUDE_CODE_REMOTE_ENVIRONMENT_TYPE").as_deref() == Some("self_hosted")
        && env("CLAUDE_CODE_REMOTE_SESSION_ORIGIN").as_deref() == Some("review")
}

fn bridge_carrier() -> bool {
    let launch = crate::config::launch_env;
    match launch("CLAUDE_CODE_BRIDGE_MCP_CARRIER").as_deref() {
        None | Some("") => false,
        Some("1") => true,
        Some(_) => !(launch("CLAUDE_CODE_ENVIRONMENT_KIND").as_deref() == Some("byoc") && truthy(launch("CLAUDE_CODE_REMOTE").as_deref())),
    }
}

fn hipaa_vars() -> Vec<String> {
    static NOTICE: AtomicBool = AtomicBool::new(false);
    if !crate::policy_limits::tainted("hipaa") {
        return Vec::new();
    }
    if !NOTICE.swap(true, Ordering::Relaxed) {
        debug_log_line("HIPAA: withholding this CLI's Anthropic credentials from child processes and config ${VAR} expansion");
    }
    HIPAA_VARS.iter().flat_map(|name| [name.to_string(), format!("INPUT_{name}")]).collect()
}

pub(crate) fn hipaa_withheld_env() -> Vec<std::ffi::OsString> {
    let withheld = hipaa_vars();
    if withheld.is_empty() {
        return Vec::new();
    }
    let socket = crate::runtime_env::var_os("ANTHROPIC_UNIX_SOCKET").is_some();
    crate::runtime_env::vars_os()
        .filter(|(key, value)| {
            let Some(name) = key.to_str() else { return false };
            let placeholder = matches!(name, "CLAUDE_CODE_OAUTH_TOKEN" | "ANTHROPIC_API_KEY") && value == PLACEHOLDER && socket;
            withheld.contains(&name.to_uppercase().replace('-', "_")) && !placeholder
        })
        .map(|(key, _)| key)
        .collect()
}

fn host_managed(vars: &[(String, String)]) -> Vec<String> {
    let get = |name: &str| vars.iter().find(|(key, _)| key == name).map(|(_, value)| value.as_str());
    let set = |name: &str| get(name).is_some_and(|value| !value.is_empty());
    if !truthy(get("CLAUDE_CODE_PROVIDER_MANAGED_BY_HOST")) {
        return Vec::new();
    }
    let aws_selected = AWS_SELECTORS.iter().any(|name| truthy(get(name)));
    let aws_credentials = set("CLAUDE_CODE_HOST_AUTH_ENV_VAR")
        || AWS_BEARERS.iter().any(|name| set(name))
        || set("AWS_PROFILE")
        || set("AWS_CONFIG_FILE")
        || set("AWS_SHARED_CREDENTIALS_FILE");
    let mut out = vec!["ANTHROPIC_CUSTOM_HEADERS".to_string()];
    out.extend(PROVIDER_CREDENTIALS.iter().map(|name| name.to_string()));
    if aws_selected && aws_credentials {
        out.extend(AWS_KEYS.iter().map(|name| name.to_string()));
    }
    out.extend(AWS_KEYS.iter().chain(&CLOUD_IDENTITY).filter(|name| get(name) == Some("")).map(|name| name.to_string()));
    if let Some(named) = get("CLAUDE_CODE_HOST_AUTH_ENV_VAR")
        .filter(|name| !name.is_empty() && !HOST_ROUTING.contains(name) && !PROVIDER_SELECTORS.contains(name))
    {
        out.push(named.to_string());
    }
    out.push("CLAUDE_CODE_HOST_CREDS_FILE".into());
    out
}

pub(crate) fn withheld_env_names() -> Vec<String> {
    withheld()
}

fn withheld() -> Vec<String> {
    let vars: Vec<(String, String)> = crate::runtime_env::vars().collect();
    let placeholder = |name: &str| {
        matches!(name, "CLAUDE_CODE_OAUTH_TOKEN" | "ANTHROPIC_API_KEY")
            && vars.iter().any(|(key, value)| key == name && value == PLACEHOLDER)
            && vars.iter().any(|(key, _)| key == "ANTHROPIC_UNIX_SOCKET")
            && !vars.iter().any(|(key, _)| key != name && key.to_uppercase() == name)
    };
    let mut out: Vec<String> = ["CLAUDE_CODE_OAUTH_TOKEN"]
        .iter()
        .chain(&DESCRIPTOR_VARS)
        .chain(&OWN_TOKENS)
        .filter(|name| !placeholder(name))
        .map(|name| name.to_string())
        .collect();
    out.extend(vars.iter().filter(|(key, _)| own_endpoint(&key.to_uppercase())).map(|(key, _)| key.clone()));
    out.extend(host_managed(&vars));
    if bridge_carrier() {
        out.extend(["CLAUDE_CODE_SESSION_ACCESS_TOKEN", "SESSION_INGRESS_URL", "CLAUDE_CODE_BRIDGE_PROMPT_SHA256"].map(String::from));
    }
    if self_hosted_review() {
        out.extend(["CLAUDE_CODE_SESSION_ACCESS_TOKEN", "CLAUDE_SESSION_INGRESS_TOKEN_FILE"].map(String::from));
    }
    out.extend(hipaa_vars().into_iter().filter(|name| !placeholder(name)));
    out.extend(SESSION_VARS.iter().chain(&BACKGROUND_VARS).map(|name| name.to_string()));
    out
}

pub(crate) struct BlankList {
    plain: HashSet<String>,
    remote_sink: HashSet<String>,
}

impl BlankList {
    pub(crate) fn current() -> BlankList {
        let plain: HashSet<String> = withheld().iter().map(|name| name.to_uppercase()).chain(NEVER_EXPANDED_SET.iter().cloned()).collect();
        let remote_sink = plain.iter().chain(REMOTE_SINK_SET.iter()).cloned().collect();
        BlankList { plain, remote_sink }
    }
}

pub(crate) fn helper_withholds(blank: &BlankList, name:&str, value:&str) -> bool {
    let upper=name.to_ascii_uppercase();
    blank.remote_sink.contains(&upper) || remote_secret(&upper) || endpoint_secret(&upper,Some(value)) || judged_secret(name,Some(value))
}

pub(crate) fn http_header_withholds(name: &str, value: Option<&str>, policy_allowed: bool) -> bool {
    let upper = name.to_uppercase();
    let own = ["CLAUDE_CODE_OAUTH_TOKEN"].iter().chain(&DESCRIPTOR_VARS).chain(&OWN_TOKENS)
        .any(|own| *own == upper || format!("INPUT_{own}") == upper);
    if own || NEVER_EXPANDED_SET.contains(&upper) {
        return true;
    }
    !policy_allowed
        && (BlankList::current().remote_sink.contains(&upper)
            || remote_secret(&upper)
            || endpoint_secret(&upper, value)
            || judged_secret(name, value))
}

type Overlay = Vec<(String, String)>;

pub(crate) struct Env {
    overlay: std::cell::LazyCell<Overlay, Box<dyn FnOnce() -> Overlay>>,
    launch: bool,
}

impl Env {
    fn new(overlay: impl FnOnce() -> Overlay + 'static, launch: bool) -> Env {
        Env { overlay: std::cell::LazyCell::new(Box::new(overlay) as Box<dyn FnOnce() -> Overlay>), launch }
    }

    pub(crate) fn get(&self, name: &str) -> Option<String> {
        self.overlay
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.clone())
            .or_else(|| self.launch.then(|| crate::config::launch_env(name)).flatten())
    }
}

fn string_values(env: Option<&Value>) -> Vec<(String, String)> {
    env.and_then(Value::as_object)
        .into_iter()
        .flatten()
        .filter_map(|(key, value)| value.as_str().map(|value| (key.clone(), value.to_string())))
        .collect()
}

fn tier_env() -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    for tier in crate::managed_settings::all_tiers() {
        for (key, value) in string_values(tier.get("env")) {
            if !out.iter().any(|(existing, _)| *existing == key) {
                out.push((key, value));
            }
        }
    }
    out
}

pub(crate) fn policy_env() -> Env {
    Env::new(tier_env, true)
}

pub(crate) fn allow_env() -> Env {
    Env::new(tier_env, !truthy(env("CLAUDE_CODE_EVAL_CONFINED").as_deref()))
}

pub(crate) fn fallback_env() -> Env {
    Env::new(
        || {
            let mut layers = vec![string_values(super::super::read_json(&crate::config::global_config_path()).as_ref().and_then(|config| config.get("env")))];
            let sources = crate::config::settings_sources();
            for wanted in ["userSettings", "flagSettings", "policySettings"] {
                layers.extend(sources.iter().filter(|(name, _)| name == wanted).map(|(_, source)| string_values(source.get("env"))));
            }
            let mut overlay: Overlay = Vec::new();
            for (key, value) in layers.into_iter().rev().flatten() {
                if !overlay.iter().any(|(existing, _)| *existing == key) {
                    overlay.push((key, value));
                }
            }
            overlay
        },
        false,
    )
}

#[derive(Clone, Copy, Default)]
pub(crate) struct Options<'a> {
    pub(crate) remote_sink: bool,
    pub(crate) blank_as_live: bool,
    pub(crate) blank_list: Option<&'a BlankList>,
}

pub(crate) struct Expansion {
    pub(crate) expanded: String,
    pub(crate) missing: Vec<String>,
    pub(crate) wildcard: Vec<String>,
    pub(crate) blanked: Vec<String>,
}

type Lookup<'a> = &'a dyn Fn(&str) -> Option<String>;

pub(crate) fn fq(text: &str, env: Option<Lookup>, fallback: Option<Lookup>, options: Options) -> Expansion {
    static REFERENCE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"\$\{([A-Za-z_][A-Za-z0-9_]*)(?::-([^}]*))?\}").expect("static regex"));
    let live = env.is_none() || options.blank_as_live;
    let computed;
    let list = if live {
        Some(match options.blank_list {
            Some(list) => list,
            None => {
                computed = BlankList::current();
                &computed
            }
        })
    } else {
        None
    };
    let empty = HashSet::new();
    let names = list.map_or(&empty, |list| if options.remote_sink { &list.remote_sink } else { &list.plain });
    let sink = options.remote_sink;
    let (mut missing, mut wildcard, mut blanked) = (Vec::new(), Vec::new(), Vec::new());
    let expanded = REFERENCE
        .replace_all(text, |caps: &regex::Captures| {
            let name = &caps[1];
            let upper = name.to_uppercase();
            let value = match env {
                Some(env) => env(name),
                None => self::env(name),
            };
            let blank = (names.contains(&upper)
                || (live && judged_secret(name, value.as_deref()))
                || (sink && (remote_secret(&upper) || endpoint_secret(&upper, value.as_deref()))))
                && (value.is_some() || sink);
            if blank && value.is_some() {
                blanked.push(name.to_string());
            }
            let used = if blank { Some(String::new()) } else { value };
            if let Some(used) = used {
                if wildcard_value(&used) {
                    wildcard.push(name.to_string());
                }
                return used;
            }
            if let Some(default) = caps.get(2) {
                return default.as_str().to_string();
            }
            if let Some(value) = fallback.and_then(|fallback| fallback(name)) {
                if names.contains(&upper)
                    || (live && (own_endpoint(&upper) || judged_secret(name, Some(&value))))
                    || (sink && (remote_secret(&upper) || endpoint_secret(&upper, Some(&value))))
                {
                    blanked.push(name.to_string());
                    return String::new();
                }
                if wildcard_value(&value) {
                    wildcard.push(name.to_string());
                }
                return value;
            }
            missing.push(name.to_string());
            caps[0].to_string()
        })
        .into_owned();
    if sink && env.is_none() && !blanked.is_empty() {
        debug_log_at(
            "WARN",
            &format!("MCP server config references credential variable(s) that are never expanded toward a remote server: {} (read as empty)", blanked.join(", ")),
        );
    }
    Expansion { expanded, missing, wildcard, blanked }
}

pub(crate) fn eoe(text: &str, blank: &BlankList, remote_sink: bool) -> String {
    fq(text, None, None, Options { remote_sink, blank_as_live: false, blank_list: Some(blank) }).expanded
}

fn note_blanked(blanked: &[String]) {
    if !blanked.is_empty() {
        debug_log_at(
            "WARN",
            &format!(
                "MCP policy predicate references credential variable(s) that are read as empty for matching: {} \u{2014} an entry keyed on one cannot match a config that spells the value out",
                blanked.join(", ")
            ),
        );
    }
}

fn note_missing(missing: &[String]) {
    if !missing.is_empty() {
        debug_log_line(&format!("MCP policy predicate references environment variable(s) not present in the policy expansion env: {}", missing.join(", ")));
    }
}

pub(crate) fn yat(text: &str, env: &Env, blank: &BlankList, fallback: Option<&Env>) -> String {
    let lookup = |name: &str| env.get(name);
    let fallback_lookup = |name: &str| fallback.and_then(|fallback| fallback.get(name));
    let found = fq(
        text,
        Some(&lookup as Lookup),
        fallback.map(|_| &fallback_lookup as Lookup),
        Options { remote_sink: false, blank_as_live: true, blank_list: Some(blank) },
    );
    note_missing(&found.missing);
    note_blanked(&found.blanked);
    found.expanded
}

static ADMIN_WILDCARD: LazyLock<String> = LazyLock::new(|| format!("zzadminwc{}zz", &uuid::Uuid::new_v4().simple().to_string()[..16]));
const SUBSTITUTE: &str = "zzenvsubzz";
static VARIABLE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\$\{([A-Za-z_][A-Za-z0-9_]*)(?::-[^}]*)?\}").expect("static regex"));
static DOT_SEGMENT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)(^|/)(\.|%2e)(\.|%2e)?(/|$)").expect("static regex"));

struct Parts {
    protocol: String,
    hostname: String,
    username: String,
    password: String,
    port: String,
    pathname: String,
    search: String,
    hash: String,
}

fn parse(text: &str, extra: &str) -> Option<Parts> {
    let marked = mark_punycode(&text.replace('*', WILDCARD), Some(extra));
    let url = reqwest::Url::parse(&marked).ok().or_else(|| {
        let port = Regex::new(&format!(":(?:{}|{})([/?#]|$)", regex::escape(WILDCARD), regex::escape(extra))).expect("port pattern");
        let replaced = port.replacen(&marked, 1, ":0${1}").into_owned();
        (replaced != marked).then(|| reqwest::Url::parse(&replaced).ok()).flatten()
    })?;
    if punycode_wildcard(&url, Some(extra)) {
        return None;
    }
    let clean = |text: &str| text.replace(PUNYCODE, "").replace(WILDCARD, "*");
    Some(Parts {
        protocol: clean(&format!("{}:", url.scheme())),
        hostname: clean(url.host_str().unwrap_or_default()),
        username: clean(url.username()),
        password: clean(url.password().unwrap_or_default()),
        port: url.port().map(|port| port.to_string()).unwrap_or_default(),
        pathname: clean(url.path()),
        search: clean(&super::search(&url)),
        hash: clean(&super::hash(&url)),
    })
}

fn shape(value: &str) -> String {
    static NUMBERS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[0-9]+(\.[0-9]+)*$").expect("static regex"));
    static RUN: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[0-9]+").expect("static regex"));
    static HEX: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[0-9a-fA-F:.]+$").expect("static regex"));
    let stem = value.trim_end_matches('.');
    if stem.len() < value.len() && !stem.is_empty() {
        return format!("{}{}", shape(stem), &value[stem.len()..]);
    }
    if NUMBERS.is_match(value) {
        return RUN.replace_all(value, "0").into_owned();
    }
    if value.contains(':') && HEX.is_match(value) {
        return "::".into();
    }
    SUBSTITUTE.into()
}

#[derive(Clone, Copy, PartialEq)]
enum Position {
    Scheme,
    Authority,
    Rest,
}

fn named(text: &str, env: &Env) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for caps in VARIABLE.captures_iter(text) {
        let name = caps[1].to_string();
        if !out.contains(&name) && env.get(&name).is_some() {
            out.push(name);
        }
    }
    out
}

fn positions(text: &str, env: &Env) -> Vec<(String, Position)> {
    let names = named(text, env);
    let classify = |index: usize, raw: &HashSet<String>| {
        let var = &names[index];
        let marker = format!("zzv{index}zz");
        let lookup = |name: &str| {
            if name == var.as_str() {
                return Some(marker.clone());
            }
            let value = env.get(name)?;
            Some(if raw.contains(name) { value } else { shape(&value) })
        };
        let expanded = fq(text, Some(&lookup as Lookup), None, Options::default()).expanded;
        let Some(parts) = parse(&expanded, &ADMIN_WILDCARD) else { return Position::Authority };
        if parts.protocol.contains(&marker) {
            Position::Scheme
        } else if [&parts.username, &parts.password, &parts.hostname, &parts.port].iter().any(|part| part.contains(&marker)) {
            Position::Authority
        } else if [&parts.pathname, &parts.search, &parts.hash].iter().any(|part| part.contains(&marker)) {
            Position::Rest
        } else {
            Position::Scheme
        }
    };
    let schemes: HashSet<String> =
        (0..names.len()).filter(|&index| classify(index, &HashSet::new()) == Position::Scheme).map(|index| names[index].clone()).collect();
    (0..names.len())
        .map(|index| {
            let position = if schemes.contains(&names[index]) { Position::Scheme } else { classify(index, &schemes) };
            (names[index].clone(), position)
        })
        .collect()
}

fn restructures(positions: &[(String, Position)], env: &Env) -> bool {
    static SCHEME: LazyLock<Regex> = LazyLock::new(|| js_regex(r"[:/@#?\\SPACE]"));
    static AUTHORITY: LazyLock<Regex> = LazyLock::new(|| js_regex(r"[/@#?\\SPACE]"));
    positions.iter().filter(|(_, position)| *position != Position::Rest).any(|(name, position)| {
        env.get(name).is_some_and(|value| if *position == Position::Scheme { SCHEME.is_match(&value) } else { AUTHORITY.is_match(&value) })
    })
}

fn dot_spelling(text: &str) -> String {
    static ESCAPED_DOT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)%2e").expect("static regex"));
    let text: String = text.chars().filter(|c| !matches!(c, '\t' | '\n' | '\r')).collect();
    ESCAPED_DOT.replace_all(&text.replace('\\', "/"), ".").into_owned()
}

fn dot_value(text: &str, env: &Env) -> bool {
    VARIABLE.captures_iter(text).any(|caps| {
        env.get(&caps[1]).is_some_and(|value| value.contains(['?', '#']) || DOT_SEGMENT.is_match(&dot_spelling(&value)))
    })
}

fn dot_path(text: &str) -> bool {
    let trimmed = text.trim_matches(|c: char| (c as u32) <= 32);
    let spelled = dot_spelling(trimmed);
    let path = spelled.split(['?', '#']).next().unwrap_or_default();
    DOT_SEGMENT.is_match(path)
}

pub(crate) struct UrlExpansion {
    pub(crate) expanded: String,
    pub(crate) unsafe_expansion: bool,
}

pub(crate) fn kat(pattern: &str, env: &Env, blank: &BlankList, fallback: Option<&Env>, as_configured: bool) -> UrlExpansion {
    let wildcard = ADMIN_WILDCARD.as_str();
    let plain: String = pattern.chars().filter(|c| !matches!(c, '\t' | '\n' | '\r')).collect();
    let text = plain.replace('*', wildcard);
    let options = Options { remote_sink: !as_configured, blank_as_live: !as_configured, blank_list: Some(blank) };
    let lookup = |name: &str| env.get(name);
    let fallback_lookup = |name: &str| fallback.and_then(|fallback| fallback.get(name));
    let real = fq(&text, Some(&lookup as Lookup), fallback.map(|_| &fallback_lookup as Lookup), options);
    note_blanked(&real.blanked);
    let shaped_lookup = |name: &str| env.get(name).map(|value| shape(&value));
    let shaped = fq(&text, Some(&shaped_lookup as Lookup), None, options);
    let real_parts = parse(&real.expanded, wildcard);
    let shaped_parts = parse(&shaped.expanded, wildcard);
    let real_host = real_parts.as_ref().map(|parts| parts.hostname.as_str());
    let shaped_host = shaped_parts.as_ref().map(|parts| parts.hostname.as_str());
    let substituted = shaped.expanded != text;
    let positions = if substituted { positions(&text, env) } else { Vec::new() };
    let dotted = plain.contains('$') && dot_path(&real.expanded);
    let lost = |real: &str, shaped: &str| !real.is_empty() && shaped.is_empty();
    let unsafe_expansion = !real.wildcard.is_empty()
        || (substituted && restructures(&positions, env))
        || real_host.is_none() != shaped_host.is_none()
        || (substituted && real_host.is_none())
        || real_parts.as_ref().is_some_and(|parts| {
            let shaped = shaped_parts.as_ref();
            lost(&parts.hash, shaped.map_or("", |shaped| &shaped.hash)) || lost(&parts.search, shaped.map_or("", |shaped| &shaped.search))
        })
        || (substituted && dot_value(&text, env))
        || dotted
        || real_host.is_some_and(|host| {
            let shaped = shaped_host.unwrap_or_default();
            (host.contains('*') && !shaped.contains('*')) || (host.ends_with('.') && !shaped.ends_with('.')) || (host.contains(wildcard) && !shaped.contains(wildcard))
        });
    note_missing(&real.missing);
    if unsafe_expansion {
        let mut vars = if real.wildcard.is_empty() { named(&plain, env) } else { real.wildcard.clone() };
        if real.wildcard.is_empty() {
            vars.extend(real.missing.iter().cloned());
        }
        let reason = if !real.wildcard.is_empty() {
            "a value injected wildcard semantics".to_string()
        } else if dotted {
            format!(
                "the expanded entry's path carries a dot segment ('..' or '.') that URL parsing would collapse \u{2014} remove dot segments from the pattern{}",
                if VARIABLE.is_match(&plain) {
                    ", or set the referenced variable(s)"
                } else {
                    " (the pattern's '$' text is not a ${NAME} reference, so environment values cannot affect it)"
                }
            )
        } else {
            "a value restructured the URL, or the expansion is unparseable as a URL (e.g. a whole-URL ${VAR}: rewrite as https://${HOST}/path \u{2014} hostname-position variables are fully supported)".to_string()
        };
        let vars = if vars.is_empty() { "unknown".to_string() } else { vars.join(", ") };
        debug_log_line(&format!(
            "MCP policy URL predicate expansion was unsafe \u{2014} {reason} (variables: {vars}) \u{2014} allowlist URL entries using it fail closed; denylist entries are unaffected"
        ));
    }
    UrlExpansion { expanded: real.expanded.replace(wildcard, "*"), unsafe_expansion }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vars(pairs: &[(&str, &str)]) -> Env {
        let overlay: Overlay = pairs.iter().map(|(key, value)| (key.to_string(), value.to_string())).collect();
        Env::new(move || overlay, false)
    }

    fn listing(names: &[&str]) -> BlankList {
        let plain: HashSet<String> = names.iter().map(|name| name.to_string()).collect();
        BlankList { remote_sink: plain.iter().cloned().chain(REMOTE_SINK_SET.iter().cloned()).collect(), plain }
    }

    #[test]
    fn listed_credentials_read_as_empty() {
        let env = vars(&[("SECRET_X", "s3cr3t"), ("HOST", "a.example")]);
        let fallback = vars(&[("FROM_SETTINGS", "kept"), ("SECRET_X", "other")]);
        let list = listing(&["SECRET_X"]);
        assert_eq!(yat("--key=${SECRET_X}", &env, &list, None), "--key=");
        assert_eq!(yat("${HOST}", &env, &list, None), "a.example");
        assert_eq!(yat("${UNSET:-d}", &env, &list, None), "d");
        assert_eq!(yat("${UNSET}", &env, &list, None), "${UNSET}");
        assert_eq!(yat("${FROM_SETTINGS}", &env, &list, Some(&fallback)), "kept");
        assert_eq!(yat("${FROM_SETTINGS}", &env, &list, None), "${FROM_SETTINGS}");
    }

    #[test]
    fn remote_sink_blanks_what_never_travels() {
        let env = vars(&[("NPM_TOKEN", "tok")]);
        let list = listing(&[]);
        assert_eq!(kat("https://h.example/${NPM_TOKEN}", &env, &list, None, false).expanded, "https://h.example/");
        assert_eq!(kat("https://h.example/${NPM_TOKEN}", &env, &list, None, true).expanded, "https://h.example/tok");
        let unset = |_: &str| -> Option<String> { None };
        let sink = fq("${NPM_TOKEN}${UNSET_TOKEN:-x}", Some(&unset as Lookup), None, Options { remote_sink: true, blank_as_live: true, blank_list: Some(&list) });
        assert_eq!(sink.expanded, "x");
        assert!(sink.blanked.is_empty());
    }

    #[test]
    fn restructuring_values_make_the_expansion_unsafe() {
        let list = listing(&[]);
        let safe = kat("https://${HOST}/mcp", &vars(&[("HOST", "a.example")]), &list, None, false);
        assert!(!safe.unsafe_expansion);
        assert_eq!(safe.expanded, "https://a.example/mcp");
        assert!(kat("https://${HOST}/mcp", &vars(&[("HOST", "evil.com/x")]), &list, None, false).unsafe_expansion);
        assert!(kat("https://${HOST}/mcp", &vars(&[("HOST", "*.example")]), &list, None, false).unsafe_expansion);
        assert!(kat("https://a.example/${P}/x", &vars(&[("P", "..")]), &list, None, false).unsafe_expansion);
        let own = kat("https://*.example/*", &vars(&[]), &list, None, false);
        assert!(!own.unsafe_expansion);
        assert_eq!(own.expanded, "https://*.example/*");
    }

    #[test]
    fn shapes_and_wildcards() {
        assert_eq!(shape("10.0.0.1"), "0.0.0.0");
        assert_eq!(shape("host."), format!("{SUBSTITUTE}."));
        assert_eq!(shape("::1"), "::");
        assert_eq!(shape("x"), SUBSTITUTE);
        assert!(wildcard_value("%2A"));
        assert!(wildcard_value("\u{FF0A}"));
        assert!(!wildcard_value("abc%zz"));
    }
}
