pub(crate) mod computer_use;
pub(crate) mod expand;
mod held;
mod ingress_token;

pub(crate) use expand::{hipaa_withheld_env, http_header_withholds, withheld_env_names};
pub(crate) use held::{could_write, holds};

use crate::util::ValueExt;
use regex::Regex;
use reqwest::Url;
use serde_json::{Map, Value};
use std::sync::LazyLock;

use super::ServerConfig;

pub(crate) const BLOCKED: &str = "Blocked by enterprise managed policy";
pub(crate) const CONNECTORS_DISABLED: &str = "Disabled by disableClaudeAiConnectors setting";
pub(crate) const NOT_APPROVED: &str = "Not approved for this project - approve it via /mcp first";
pub(crate) const RESERVED: &str = "Refused - Claude Code reserves this address for its own use";

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Scope {
    Enterprise,
    Managed,
    Local,
    User,
    Project,
    Dynamic,
    Plugin,
    Agent,
    ClaudeAi,
}

impl Scope {
    pub(crate) fn of_source(source: &str) -> Scope {
        match source {
            "enterprise" => Scope::Enterprise,
            "managed" => Scope::Managed,
            "local" => Scope::Local,
            "user" => Scope::User,
            "project" => Scope::Project,
            "plugin" => Scope::Plugin,
            "agent" => Scope::Agent,
            "claudeai" => Scope::ClaudeAi,
            _ => Scope::Dynamic,
        }
    }

    pub(crate) fn file_backed(self) -> bool {
        matches!(self, Scope::Enterprise | Scope::Managed | Scope::Local | Scope::User | Scope::Project)
    }

    pub(crate) fn organization(self) -> bool {
        matches!(self, Scope::Enterprise | Scope::Managed)
    }

    fn session_supplied(self) -> bool {
        matches!(self, Scope::Dynamic | Scope::Plugin | Scope::Agent | Scope::ClaudeAi)
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Refusal {
    ManagedPolicy,
    ProjectApproval,
}

impl Refusal {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Refusal::ManagedPolicy => "managed-policy",
            Refusal::ProjectApproval => "project-approval",
        }
    }
}

#[derive(Default)]
struct Entry {
    name: Option<String>,
    command: Option<Vec<String>>,
    url: Option<String>,
}

impl Entry {
    fn parse(value: &Value) -> Entry {
        Entry {
            name: value.str_at("serverName").map(str::to_string),
            command: value.array_at("serverCommand").and_then(|parts| {
                parts.iter().map(|part| part.as_str().map(str::to_string)).collect()
            }),
            url: value.str_at("serverUrl").map(str::to_string),
        }
    }
}

pub(crate) struct Policy {
    denied: Option<Vec<Entry>>,
    allowed: Option<Vec<Entry>>,
    connectors_disabled: bool,
    plugin_only: bool,
    exclusive: bool,
    local_allowed: Option<Vec<Entry>>,
}

fn is_true(value: Option<&Value>, key: &str) -> bool {
    value.and_then(|value| value.get(key)) == Some(&Value::Bool(true))
}

fn merged(sources: &[(String, Value)], key: &str) -> Option<Value> {
    let mut out: Option<Value> = None;
    for (_, source) in sources {
        if let Some(value) = source.get(key) {
            out = Some(crate::managed_settings::merge_setting(key, out.as_ref(), value));
        }
    }
    out
}

fn array(value: Option<&Value>) -> &[Value] {
    value.and_then(Value::as_array).map_or(&[], Vec::as_slice)
}

fn entries(value: &Value) -> Vec<Entry> {
    array(Some(value)).iter().map(Entry::parse).collect()
}

impl Policy {
    pub(crate) fn current() -> Policy {
        let sources = crate::config::settings_sources();
        let tiers = crate::managed_settings::admin_tiers();
        Policy { exclusive: super::enterprise_config().present, ..Policy::from_parts(&sources, &tiers) }
    }

    fn from_parts(sources: &[(String, Value)], tiers: &[Map<String, Value>]) -> Policy {
        let slot = sources.iter().find(|(name, _)| name == "policySettings").map(|(_, value)| value);
        let own_denied = merged(sources, "deniedMcpServers");
        let tier_denied: Vec<&Value> = tiers.iter().flat_map(|tier| array(tier.get("deniedMcpServers"))).collect();
        let denied = (own_denied.is_some() || !tier_denied.is_empty()).then(|| {
            let mut seen = std::collections::HashSet::new();
            array(own_denied.as_ref())
                .iter()
                .chain(tier_denied)
                .filter(|entry| seen.insert(entry.to_string()))
                .map(Entry::parse)
                .collect()
        });
        let locked = is_true(slot, "allowManagedMcpServersOnly")
            || tiers.iter().any(|tier| tier.get("allowManagedMcpServersOnly") == Some(&Value::Bool(true)));
        let allowed = if locked {
            slot.and_then(|slot| slot.get("allowedMcpServers")).filter(|value| !value.is_null())
                .or_else(|| tiers.iter().find_map(|tier| tier.get("allowedMcpServers")))
                .cloned()
        } else {
            merged(sources, "allowedMcpServers")
        };
        let allowed = allowed.filter(|value| js_truthy(value)).map(|value| entries(&value));
        let connectors_disabled = sources.iter().any(|(_, source)| is_true(Some(source), "disableClaudeAiConnectors"))
            || tiers.iter().any(|tier| tier.get("disableClaudeAiConnectors") == Some(&Value::Bool(true)));
        let plugin_only = match slot.and_then(|slot| slot.get("strictPluginOnlyCustomization")) {
            Some(Value::Bool(true)) => true,
            Some(Value::Array(surfaces)) => surfaces.iter().any(|surface| surface == "mcp"),
            _ => false,
        };
        let local_allowed = local_servers_limited(tiers).then(|| {
            tiers.iter().find_map(|tier| tier.get("allowedMcpServers")).map(entries).unwrap_or_default()
        });
        Policy { denied, allowed, connectors_disabled, plugin_only, exclusive: false, local_allowed }
    }

    pub(crate) fn claudeai_locked_out() -> bool {
        let tiers = crate::managed_settings::admin_tiers();
        let slot = crate::config::settings_sources().into_iter().find(|(name, _)| name == "policySettings").map(|(_, value)| value);
        super::enterprise_config().present
            && !tiers.iter().any(|tier| tier.get("allowAllClaudeAiMcps") == Some(&Value::Bool(true)))
            && !is_true(slot.as_ref(), "allowAllClaudeAiMcps")
    }

    pub(crate) fn exclusive(&self) -> bool {
        self.exclusive
    }

    pub(crate) fn connectors_disabled(&self) -> bool {
        self.connectors_disabled
    }

    pub(crate) fn plugin_only(&self) -> bool {
        self.plugin_only
    }

    pub(crate) fn denies(&self, name: &str, config: Option<&ServerConfig>) -> bool {
        let Some(denied) = &self.denied else { return false };
        if denied.iter().any(|entry| entry.name.as_deref() == Some(name)) {
            return true;
        }
        let Some(config) = config else { return false };
        if name == CHROME && chrome_toolbox(config) && self.denies(name, Some(&chrome_stdio())) {
            return true;
        }
        let handed = config.transport_name() == "claudeai-proxy" && config.extra.str_at("scope") != Some("claudeai");
        let handed_id = config.extra.str_at("id").filter(|_| handed);
        if let Some(id) = handed_id {
            let listed = super::connector_by_id(id);
            if listed.is_some_and(|(listed_name, listed_config)| self.denies(&listed_name, Some(&listed_config))) {
                return true;
            }
        }
        let url_entries = denied.iter().any(|entry| entry.url.is_some());
        let parts = command_line(config).filter(|_| denied.iter().any(|entry| entry.command.is_some()));
        let url = config.url.as_deref().filter(|_| url_entries);
        let proxied = match handed_id.filter(|_| url_entries) {
            Some(id) => handed_connector_addresses(id, &super::connector_sibling_ids(id)),
            None => Vec::new(),
        };
        if parts.is_none() && url.is_none() && proxied.is_empty() {
            return false;
        }
        let (env, fallback, blank) = (expand::policy_env(), expand::fallback_env(), expand::BlankList::current());
        if let Some(parts) = parts {
            let command: Vec<String> = parts.iter().map(|part| expand::eoe(part, &blank, false)).collect();
            let denied_command = |wanted: &Vec<String>| {
                wanted.iter().map(|part| expand::yat(part, &env, &blank, Some(&fallback))).collect::<Vec<_>>() == command
            };
            if denied.iter().filter_map(|entry| entry.command.as_ref()).any(denied_command) {
                return true;
            }
        }
        if url.is_some() || !proxied.is_empty() {
            let mut addresses: Vec<String> = url.map(|url| vec![expand::eoe(url, &blank, true), expand::eoe(url, &blank, false)]).unwrap_or_default();
            addresses.extend(proxied.into_iter().filter(|address| Some(address.as_str()) != url));
            let upstream: Vec<String> = addresses
                .iter()
                .filter_map(|address| Url::parse(address).ok())
                .filter(|parsed| INGRESS_PATHS.iter().any(|marker| parsed.as_str().contains(marker)))
                .flat_map(|parsed| parsed.query_pairs().filter(|(key, _)| key == "mcp_url").map(|(_, value)| value.into_owned()).collect::<Vec<_>>())
                .collect();
            let mut upstream_matched = false;
            for pattern in denied.iter().filter_map(|entry| entry.url.as_deref()) {
                let patterns = [false, true].map(|as_configured| expand::kat(pattern, &env, &blank, Some(&fallback), as_configured).expanded);
                if addresses.iter().any(|address| patterns.iter().any(|pattern| url_matches(address, pattern))) {
                    return true;
                }
                upstream_matched |= upstream.iter().any(|address| patterns.iter().any(|pattern| url_matches(address, pattern)));
            }
            if upstream_matched {
                static NOTED: LazyLock<parking_lot::Mutex<std::collections::HashSet<String>>> = LazyLock::new(Default::default);
                if !name.is_empty() && NOTED.lock().insert(name.to_string()) {
                    crate::skills::debug_log_at(
                        "WARN",
                        &format!(
                            "MCP server {} is blocked by deniedMcpServers: a serverUrl entry matched the address in its mcp_url parameter, though no entry matches the url it connects to. If that is not intended, narrow the entries that match that address.",
                            serde_json::to_string(name).unwrap_or_default()
                        ),
                    );
                }
                return true;
            }
        }
        false
    }

    fn denies_connector_by_display_name(&self, config: &ServerConfig) -> bool {
        let Some(denied) = &self.denied else { return false };
        let Some(display) = config.extra.str_at("displayName").filter(|_| config.plugin_source.is_none()) else {
            return false;
        };
        let wanted = format!("claude.ai {display}");
        denied.iter().any(|entry| entry.name.as_deref() == Some(wanted.as_str()))
    }

    pub(crate) fn allows(&self, name: &str, config: Option<&ServerConfig>, scope: Option<Scope>) -> bool {
        if let (Some(config), Some(scope)) = (config, scope) {
            if reserved_route(config, scope) {
                return false;
            }
        }
        if self.denies(name, config) || config.is_some_and(|cfg| scope == Some(Scope::Dynamic) && self.denies_connector_by_display_name(cfg)) {
            return false;
        }
        if let Some(config) = config.filter(|cfg| scope == Some(Scope::Dynamic) && artifact_server(name, cfg)) {
            if !crate::policy_limits::allowed("allow_cobalt_plinth") { return false; }
            if artifact_fields(config) { return true; }
        }
        if scope.is_some_and(Scope::organization)
            && config.is_none_or(|cfg| cfg.plugin_source.is_none())
            && !(scope == Some(Scope::Enterprise) && super::enterprise_server(name).is_some_and(|entry| expanded_from_env(&entry)))
        {
            return true;
        }
        if config.is_some_and(crate::mods::loopback::serves) {
            return true;
        }
        if let (Some(local), Some(cfg)) = (&self.local_allowed, config) {
            if command_line(cfg).is_some() && !admits(local, name, Some(cfg)) {
                return false;
            }
        }
        match &self.allowed {
            Some(allowed) => admits(allowed, name, config),
            None => true,
        }
    }

    pub(crate) fn lists_for_approval(&self, name: &str, config: &ServerConfig) -> bool {
        self.local_allowed.is_none() || self.allows(name, Some(config), Some(Scope::Project))
    }
}

fn handed_connector_addresses(id: &str, siblings: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for address in std::iter::once(id).chain(siblings.iter().map(String::as_str)).flat_map(proxy_addresses) {
        if !out.contains(&address) {
            out.push(address);
        }
    }
    out
}

fn proxy_addresses(id: &str) -> Vec<String> {
    if id.is_empty() || !id.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-') {
        return Vec::new();
    }
    let key = super::connector_index_key(id);
    let alternate = key.strip_prefix("mcpsrv").map_or_else(|| key.clone(), |rest| format!("mcprs{rest}"));
    let own = crate::startup_fetch::connector_proxy_url(&key);
    let other = crate::startup_fetch::connector_proxy_url(&alternate);
    if own == other { vec![own] } else { vec![own, other] }
}

fn local_servers_limited(tiers: &[Map<String, Value>]) -> bool {
    tiers.iter().any(|tier| tier.get("disableLocalMcpServers") == Some(&Value::Bool(true)))
}

pub(crate) fn local_servers_disabled() -> bool {
    local_servers_limited(&crate::managed_settings::admin_tiers())
}

pub(crate) const LOCAL_SERVERS_BLOCKED: &str = "Your organization blocks MCP servers that run on this computer unless your admin allows them.";

fn expanded_from_env(entry: &Value) -> bool {
    static REFERENCE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"\$\{([A-Za-z_][A-Za-z0-9_]*)(?::-[^}]*)?\}").expect("static regex"));
    let refers = |value: Option<&Value>| value.and_then(Value::as_str).is_some_and(|text| REFERENCE.is_match(text));
    let values = |value: Option<&Value>| -> Vec<Value> {
        match value {
            Some(Value::Array(items)) => items.clone(),
            Some(Value::Object(map)) => map.values().cloned().collect(),
            _ => Vec::new(),
        }
    };
    match entry.str_at("type") {
        None | Some("stdio") => refers(entry.get("command")) || values(entry.get("args")).iter().any(|arg| refers(Some(arg))),
        Some("sse" | "http" | "ws") => refers(entry.get("url")) || values(entry.get("headers")).iter().any(|header| refers(Some(header))),
        _ => false,
    }
}

fn admits(allowed: &[Entry], name: &str, config: Option<&ServerConfig>) -> bool {
    if allowed.is_empty() {
        return false;
    }
    let by_name = || allowed.iter().any(|entry| entry.name.as_deref() == Some(name));
    let Some(config) = config else { return by_name() };
    if let Some(parts) = command_line(config) {
        if !allowed.iter().any(|entry| entry.command.is_some()) {
            return by_name();
        }
        let (env, blank) = (expand::allow_env(), expand::BlankList::current());
        let command: Vec<String> = parts.iter().map(|part| expand::eoe(part, &blank, false)).collect();
        return allowed
            .iter()
            .filter_map(|entry| entry.command.as_ref())
            .any(|wanted| wanted.iter().map(|part| expand::yat(part, &env, &blank, None)).collect::<Vec<_>>() == command);
    }
    if let Some(url) = config.url.as_deref() {
        if allowed.iter().any(|entry| entry.url.is_some()) {
            let (env, blank) = (expand::allow_env(), expand::BlankList::current());
            let address = expand::eoe(url, &blank, true);
            // An entry whose expansion a value would restructure fails
            // closed.
            return allowed.iter().filter_map(|entry| entry.url.as_deref()).any(|pattern| {
                let found = expand::kat(pattern, &env, &blank, None, false);
                !found.unsafe_expansion && url_matches(&address, &found.expanded)
            });
        }
    }
    by_name()
}

impl Policy {
    pub(crate) fn blocks(&self, name: &str, config: &ServerConfig, scope: Scope, leaves_stray_memory_route: bool) -> bool {
        let kind = config.transport_name();
        if artifact_server(name, config) && !crate::policy_limits::allowed("allow_cobalt_plinth") { return true; }
        let chrome_command = kind == "stdio"
            && (config.command.as_deref().is_some_and(|command| command.contains("--claude-in-chrome-mcp"))
                || config.args.iter().any(|arg| arg.contains("--claude-in-chrome-mcp")));
        let chrome_named = super::sanitize(name) == CHROME;
        let host_chrome = kind == "sdk"
            && chrome_named
            && (!(crate::env_registry::env_bool("CLAUDE_CODE_REMOTE") || crate::env_registry::env_bool("CLAUDE_CODE_IS_COWORK"))
                || matches!(crate::env_registry::env_str("CLAUDE_CODE_ENTRYPOINT").as_deref(), Some("claude-desktop" | "claude-desktop-3p")));
        if ((kind != "sdk" && (chrome_named || chrome_command)) || host_chrome)
            && !crate::policy_limits::allowed("allow_claude_browser_extension")
        {
            return true;
        }
        if kind != "sdk" && super::sanitize(name) == super::COMPUTER_USE
            && (crate::policy_limits::tainted("hipaa") || computer_use::unsupported_macos())
        {
            return true;
        }
        if kind != "sdk" && reserved_route(config, scope) {
            return true;
        }
        if let Some(url) = config.url.as_deref() {
            if names_reserved_server(url) {
                return true;
            }
        }
        if !leaves_stray_memory_route && stray_memory_route(name, config, scope) && !memory_route_lifted() {
            return true;
        }
        if kind == "claudeai-proxy" && self.connectors_disabled {
            return true;
        }
        if !scope.session_supplied() || kind == "sdk" {
            return false;
        }
        if kind == "sse-ide" || kind == "ws-ide" {
            return self.denies(name, Some(config));
        }
        !self.allows(name, Some(config), Some(scope))
    }

    pub(crate) fn refusal(&self, name: &str, config: &ServerConfig, scope: Scope) -> Option<Refusal> {
        if self.blocks(name, config, scope, false) {
            return Some(Refusal::ManagedPolicy);
        }
        if !scope.file_backed() {
            return None;
        }
        if !self.allows(name, Some(config), Some(scope)) {
            return Some(Refusal::ManagedPolicy);
        }
        ((self.plugin_only || self.exclusive) && !scope.organization()).then_some(Refusal::ManagedPolicy)
    }
}

pub(crate) fn failure(refusal: Refusal, name: &str, config: &ServerConfig, scope: Scope) -> (&'static str, &'static str) {
    match refusal {
        Refusal::ProjectApproval => (NOT_APPROVED, "APPROVAL_REQUIRED"),
        Refusal::ManagedPolicy if reserved(name, config, scope) => (RESERVED, "POLICY_BLOCKED"),
        Refusal::ManagedPolicy => (BLOCKED, "POLICY_BLOCKED"),
    }
}

pub(crate) fn reserved_refusal(name: &str) -> String {
    let quoted = crate::mcp_oauth::quoted_name(name);
    format!("Claude Code refuses MCP server \"{quoted}\" because it reserves that address for its own use. No administrator set this. Retrying won't help, only removing it or changing its address.")
}

pub(crate) fn reconnect_refusal(refusal: Refusal, name: &str, config: &ServerConfig, scope: Scope) -> String {
    let quoted = crate::mcp_oauth::quoted_name(name);
    match refusal {
        Refusal::ProjectApproval => format!("\"{quoted}\" is a project-scope MCP server (.mcp.json) that is not approved for this project \u{2014} approve it via /mcp first, then authenticate or reconnect it"),
        Refusal::ManagedPolicy if reserved(name, config, scope) => reserved_refusal(name),
        Refusal::ManagedPolicy => format!("MCP server {quoted} is blocked by enterprise managed policy"),
    }
}

pub(crate) fn add_scope_refusal() -> Option<String> {
    let policy = Policy::current();
    if policy.exclusive {
        let note = super::enterprise_note();
        return Some(format!(
            "Cannot add MCP server: enterprise MCP configuration is active and has exclusive control over MCP servers{}",
            note.map(|note| format!(". {note}")).unwrap_or_default()
        ));
    }
    policy.plugin_only.then(|| "Cannot add MCP server: your organization's managed settings allow only MCP servers that plugins provide. Install a plugin that provides this server, or ask your administrator to make it available.".to_string())
}

pub(crate) fn add_refusal(name: &str, entry: &Value) -> Option<String> {
    let policy = Policy::current();
    let config = serde_json::from_value::<ServerConfig>(entry.clone()).ok();
    if policy.denies(name, config.as_ref()) {
        return Some(format!("Cannot add MCP server \"{name}\": server is explicitly blocked by enterprise policy"));
    }
    if !policy.allows(name, config.as_ref(), None) {
        return Some(format!("Cannot add MCP server \"{name}\": not allowed by enterprise policy"));
    }
    None
}

fn command_line(config: &ServerConfig) -> Option<Vec<String>> {
    if config.transport_name() != "stdio" {
        return None;
    }
    let mut parts = vec![config.command.clone().unwrap_or_default()];
    parts.extend(config.args.iter().cloned());
    Some(parts)
}

const WILDCARD: &str = "zzwildcard8f3a1c5e2b7d9046zz";
const PUNYCODE: &str = "zzpunycode8f3a1c5e2b7d9046zz";

fn glob(pattern: &str, text: &str) -> bool {
    let parts: Vec<&str> = pattern.split('*').collect();
    if parts.len() == 1 {
        return pattern == text;
    }
    let first = parts[0];
    let last = parts[parts.len() - 1];
    if text.len() < first.len() + last.len() || !text.starts_with(first) || !text.ends_with(last) {
        return false;
    }
    let end = text.len() - last.len();
    let mut at = first.len();
    for part in parts[1..parts.len() - 1].iter().filter(|part| !part.is_empty()) {
        match text.get(at..end).and_then(|window| window.find(part)) {
            Some(found) => at += found + part.len(),
            None => return false,
        }
    }
    true
}

fn glob_segments(pattern: &str, text: &str) -> bool {
    let pattern: Vec<&str> = pattern.split('/').collect();
    let text: Vec<&str> = text.split('/').collect();
    pattern.len() == text.len() && pattern.iter().zip(&text).all(|(pattern, text)| glob(pattern, text))
}

fn mark_punycode(text: &str, extra: Option<&str>) -> String {
    static LABEL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)[a-z0-9-]+").expect("static regex"));
    LABEL
        .replace_all(text, |caps: &regex::Captures| {
            let label = &caps[0];
            let holds = label.contains(WILDCARD) || extra.is_some_and(|extra| label.contains(extra));
            if label.len() >= 4 && label[..4].eq_ignore_ascii_case("xn--") && holds {
                format!("{PUNYCODE}{label}")
            } else {
                label.to_string()
            }
        })
        .into_owned()
}

fn punycode_wildcard(url: &Url, extra: Option<&str>) -> bool {
    matches!(url.scheme(), "http" | "https" | "ws" | "wss" | "ftp" | "file")
        && url.host_str().unwrap_or_default().split('.').any(|label| {
            label.starts_with("xn--") && (label.contains(WILDCARD) || extra.is_some_and(|extra| label.contains(extra)))
        })
}

fn search(url: &Url) -> String {
    url.query().filter(|query| !query.is_empty()).map(|query| format!("?{query}")).unwrap_or_default()
}

fn hash(url: &Url) -> String {
    url.fragment().filter(|fragment| !fragment.is_empty()).map(|fragment| format!("#{fragment}")).unwrap_or_default()
}

fn host(url: &Url) -> String {
    let name = url.host_str().unwrap_or_default();
    match url.port() {
        Some(port) => format!("{name}:{port}"),
        None => name.to_string(),
    }
}

pub(crate) fn url_matches(url: &str, pattern: &str) -> bool {
    if pattern == "*" {
        return true;
    }
    let Ok(server) = Url::parse(url) else { return false };
    let marked = mark_punycode(&pattern.replace('*', WILDCARD), None);
    let mut any_port = false;
    let parsed = Url::parse(&marked).ok().or_else(|| {
        let port = Regex::new(&format!(":{WILDCARD}([/?#]|$)")).expect("static regex");
        let replaced = port.replacen(&marked, 1, ":0$1").into_owned();
        (replaced != marked).then(|| Url::parse(&replaced).ok()).flatten().inspect(|_| any_port = true)
    });
    let Some(wanted) = parsed.filter(|wanted| !punycode_wildcard(wanted, None)) else {
        let text = format!("{}://{}{}{}", server.scheme(), host(&server), server.path(), search(&server));
        return glob_segments(pattern, &text);
    };
    if wanted.scheme() != WILDCARD && wanted.scheme() != server.scheme() {
        return false;
    }
    let server_host = server.host_str().unwrap_or_default();
    let server_host = server_host.strip_suffix('.').unwrap_or(server_host).to_lowercase();
    let wanted_host = wanted.host_str().unwrap_or_default().replace(PUNYCODE, "");
    let wanted_host = wanted_host.strip_suffix('.').unwrap_or(&wanted_host).to_lowercase().replace(WILDCARD, "*");
    if !glob(&wanted_host, &server_host) {
        return false;
    }
    if wanted.port().is_none() && wanted.host_str().unwrap_or_default().contains(WILDCARD) {
        any_port = true;
    }
    if !any_port && wanted.port() != server.port() {
        return false;
    }
    if matches!(wanted.path(), "/" | "") && search(&wanted).is_empty() && !marked.ends_with('/') {
        return true;
    }
    let wanted_path = format!("{}{}", wanted.path(), search(&wanted)).replace(PUNYCODE, "").replace(WILDCARD, "*");
    glob(&wanted_path, &format!("{}{}", server.path(), search(&server)))
}

const INGRESS_PATHS: [&str; 4] = ["/v2/session_ingress/shttp/mcp/", "/v2/session_ingress/mcp/ws/", "/v2/ccr-sessions/", "/v1/code/"];
const SESSION_PATHS: [&str; 4] = ["/v2/ccr-sessions/", "/v1/code/sessions/", "/v2/session_ingress/shttp/mcp/", "/v2/session_ingress/mcp/ws/"];
const ROUTE_PATHS: [&str; 6] = [
    "/v2/ccr-sessions/",
    "/v1/code/sessions/",
    "/v2/session_ingress/shttp/mcp/",
    "/v2/session_ingress/mcp/ws/",
    "/v1/code/local/",
    "/v1/code/mcp/",
];
const MEMORY: &str = "memory";
const MEMORY_SERVER_ID: &str = "a471caf9-e559-5ad8-836c-4e5972877185";
const TOOLBOX_SERVER_ID: &str = "758bbc64-7e6c-5dab-a3a5-2a4c7ca423fc";
const CHROME: &str = "claude-in-chrome";
const ANY_SESSION: &str = "-";
const NIL_UUID: &str = "00000000-0000-0000-0000-000000000000";

static SESSION_ROUTE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^/v2/ccr-sessions/([A-Za-z0-9_-]+)/mcp$").expect("static regex"));
static CODE_ROUTE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^/v1/code/sessions/([A-Za-z0-9_-]+)/mcp$").expect("static regex"));
static SHTTP_ROUTE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^/v2/session_ingress/shttp/mcp/([A-Za-z0-9_-]+)$").expect("static regex"));
static WS_ROUTE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^/v2/session_ingress/mcp/ws/([A-Za-z0-9_-]+)$").expect("static regex"));
static MEMORY_ROUTE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^/v2/ccr-sessions/[A-Za-z0-9_-]+/memory/mcp$").expect("static regex"));

const JS_SPACE: &str = r"\t\n\x0B\x0C\r \x{a0}\x{1680}\x{2000}-\x{200a}\x{2028}\x{2029}\x{202f}\x{205f}\x{3000}\x{feff}";

fn js_regex(pattern: &str) -> Regex {
    Regex::new(&pattern.replace("SPACE", JS_SPACE)).expect("static regex")
}

static CONTROL_OR_BACKSLASH: LazyLock<Regex> = LazyLock::new(|| js_regex(r"[\\\p{Cc}]"));
static UNSAFE: LazyLock<Regex> = LazyLock::new(|| js_regex(r"[%?#\\SPACE\p{Cc}]"));
static URL_HEAD: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^(?:https?|wss?)://(?:[^/?#\\]*@)?[^/?#\\@:]+(?::[^/?#\\@]*)?(?:[/?#\\]|$)").expect("static regex"));
static FILLER: LazyLock<Regex> = LazyLock::new(|| js_regex(r"[SPACE\p{Cc}\x{fffd}+]"));
static SPLIT_ESCAPE: LazyLock<Regex> = LazyLock::new(|| js_regex(r"(?i)%[SPACE\p{Cc}\x{fffd}+]*([0-9a-f])[SPACE\p{Cc}\x{fffd}+]*([0-9a-f])"));
static ESCAPE_RUN: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)(?:%[0-9a-f]{2})+").expect("static regex"));
static ESCAPE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)%[0-9a-f]{2}").expect("static regex"));
static ASCII_ESCAPE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)%[0-7][0-9a-f]").expect("static regex"));
static WORD_BREAK: LazyLock<Regex> = LazyLock::new(|| js_regex(r"[^a-z0-9_\-SPACE\p{Cc}\x{fffd}+]+"));
static TOKEN_BREAK: LazyLock<Regex> = LazyLock::new(|| js_regex(r"[SPACE\p{Cc}\x{fffd}+]+"));

fn js_len(text: &str) -> usize {
    text.encode_utf16().count()
}

fn uniq(values: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for value in values {
        if !out.contains(&value) {
            out.push(value);
        }
    }
    out
}

fn ingress_base() -> Option<String> {
    crate::config::launch_env("SESSION_INGRESS_URL").or_else(|| crate::config::launch_env("ANTHROPIC_BASE_URL"))
}

fn own_session_ids() -> Vec<String> {
    ["CLAUDE_CODE_REMOTE_SESSION_ID", "CLAUDE_CODE_SESSION_ID"]
        .iter()
        .filter_map(|name| crate::config::launch_env(name))
        .filter(|id| {
            (id.starts_with("session_") || id.starts_with("cse_"))
                && id.bytes().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
                && !strip_session_prefix(id).is_empty()
        })
        .collect()
}

fn strip_session_prefix(id: &str) -> &str {
    id.strip_prefix("session_").or_else(|| id.strip_prefix("cse_")).unwrap_or(id)
}

fn cloud_session() -> bool {
    if crate::config::launch_env_os("SESSION_INGRESS_URL").is_some() {
        return true;
    }
    if crate::runtime_env::var("CLAUDE_CODE_SESSION_ACCESS_TOKEN").is_ok_and(|token| !token.is_empty()) {
        return true;
    }
    ingress_token::present()
}

pub(crate) fn session_ingress_token() -> Option<String> {
    ingress_token::token()
}

fn origin(url: &Url) -> String {
    match url.scheme() {
        "wss" => format!("https://{}", host(url)),
        "ws" => format!("http://{}", host(url)),
        _ => url.origin().ascii_serialization(),
    }
}

pub(crate) fn on_ingress(url: &str) -> bool {
    let Some(base) = ingress_base() else { return false };
    let (Ok(url), Ok(base)) = (Url::parse(url), Url::parse(&base)) else { return false };
    origin(&url) == base.origin().ascii_serialization() && INGRESS_PATHS.iter().any(|path| url.path().contains(path))
}

const BRIDGE_SERVER: &str = "claude-code-remote";

pub(crate) fn cloud_service_server(name: &str, config: &ServerConfig) -> bool {
    if !config.url.as_deref().is_some_and(on_ingress) {
        return false;
    }
    match crate::config::launch_env("CLAUDE_CODE_BRIDGE_MCP_CARRIER").as_deref() {
        None | Some("") => true,
        Some("1") => config.extra.str_at("scope") == Some("dynamic") && name == BRIDGE_SERVER,
        Some(_) => false,
    }
}

const CLOUD_SERVERS: [(&str, &[&str]); 6] = [
    (TOOLBOX_SERVER_ID, &[CHROME]),
    ("63d0e670-f310-5da6-b45c-86ffaf444223", &["claude_ai"]),
    ("667a974b-0f6b-57fc-8973-52854120fcb3", &["widgets"]),
    ("bf7c680d-5fdc-5ef4-b4a0-abadb619bf0a", &[BRIDGE_SERVER, "Claude_Code_Remote", "bf7c680d-5fdc-5ef4-b4a0-abadb619bf0a"]),
    (MEMORY_SERVER_ID, &[MEMORY]),
    ("2cd180e1-ecb6-5156-82c8-41224ae6346e", &["claude-artifacts"]),
];

static SERVICE_ROUTES: LazyLock<[Regex; 3]> = LazyLock::new(|| {
    [
        r"^/v2/ccr-sessions/[A-Za-z0-9_-]+/[A-Za-z0-9_-]+/mcp(?:/[A-Za-z0-9_-]+)?$",
        r"^/v1/code/sessions/[A-Za-z0-9_-]+/[A-Za-z0-9_-]+/mcp(?:/[A-Za-z0-9_-]+)?$",
        r"^/v1/code/mcp/[A-Za-z0-9_-]+(?:/[A-Za-z0-9_-]+)?$",
    ]
    .map(|pattern| Regex::new(pattern).expect("static regex"))
});

pub(crate) fn cloud_service_provided(url: &Url) -> bool {
    let path = url.path();
    if UNSAFE.is_match(path) || posix_normalize(path) != path {
        return false;
    }
    let lowered = path.to_lowercase();
    let Some(start) = INGRESS_PATHS.iter().filter_map(|marker| lowered.find(marker)).min() else { return false };
    let route = &path[start..];
    let toolboxes: Vec<String> = url.query_pairs().filter(|(key, _)| key == "toolbox_mcp_server_id").map(|(_, value)| value.into_owned()).collect();
    let servers_of = |id: &str| CLOUD_SERVERS.iter().find(|(known, _)| *known == id.to_lowercase()).map(|(_, names)| *names);
    if !toolboxes.iter().all(|id| servers_of(id).is_some()) {
        return false;
    }
    let session = SESSION_ROUTE.captures(route).or_else(|| CODE_ROUTE.captures(route)).map(|caps| caps[1].to_string());
    let (1, Some(session)) = (toolboxes.len(), session) else {
        return SERVICE_ROUTES.iter().any(|pattern| pattern.is_match(route));
    };
    let ids: Vec<String> = url.query_pairs().filter(|(key, _)| key == "mcp_server_id").map(|(_, value)| value.into_owned()).collect();
    let sessions = if session == ANY_SESSION { own_session_ids() } else { vec![session] };
    toolboxes.iter().all(|toolbox| {
        ids.len() < 2
            && ids.first().is_none_or(|id| {
                id.is_empty()
                    || servers_of(toolbox).unwrap_or_default().iter().any(|server| {
                        sessions.iter().any(|session| session_scoped(strip_session_prefix(session), server).contains(id))
                    })
            })
    })
}

fn reserved_route(config: &ServerConfig, scope: Scope) -> bool {
    config.url.as_deref().is_some_and(on_ingress) && scope != Scope::Dynamic
}

fn names_reserved_server(url: &str) -> bool {
    if !on_ingress(url) {
        return false;
    }
    let Ok(parsed) = Url::parse(url) else { return false };
    let ids: Vec<String> = ["mcp_server_id", "toolbox_mcp_server_id"]
        .iter()
        .flat_map(|key| parsed.query_pairs().filter(|(name, _)| name.as_ref() == *key).map(|(_, value)| value.into_owned()).collect::<Vec<_>>())
        .collect();
    if ids.is_empty() {
        return false;
    }
    let Ok(decoded) = decode_uri_component(parsed.path()) else { return true };
    let normalized = posix_normalize(&decoded);
    let session = [&*SESSION_ROUTE, &*CODE_ROUTE, &*SHTTP_ROUTE, &*WS_ROUTE].iter().find_map(|route| {
        route.captures(parsed.path()).or_else(|| route.captures(&normalized)).map(|caps| caps[1].to_string())
    });
    if session.is_none()
        && SESSION_PATHS.iter().any(|path| parsed.path().contains(path) || decoded.contains(path) || normalized.contains(path))
    {
        return true;
    }
    let own = own_session_ids();
    if session.as_deref() == Some(ANY_SESSION) && own.is_empty() {
        return true;
    }
    let mut known = vec![TOOLBOX_SERVER_ID.to_string()];
    for id in &own {
        known.extend(session_scoped(strip_session_prefix(id), CHROME));
    }
    let scoped = session.as_deref().map(|id| session_scoped(strip_session_prefix(id), CHROME)).unwrap_or_default();
    ids.iter().any(|id| known.contains(id) || scoped.contains(id) || id.to_lowercase() == CHROME)
}

fn artifact_server(name: &str, cfg: &ServerConfig) -> bool {
    if name != "claude-artifacts" || cfg.kind.as_deref() != Some("http") || !crate::env_registry::env_bool("CLAUDE_CODE_REMOTE") { return false; }
    let Some(raw) = cfg.url.as_deref() else { return false };
    let Ok(url) = Url::parse(raw) else { return false };
    if !on_ingress(raw) || url.username() != "" || url.password().is_some() || url.fragment().is_some()
        || url.query().is_none_or(|q| q.contains(';')) { return false; }
    if !(url.scheme() == "https" && matches!(url.host_str(), Some("api.anthropic.com" | "api-staging.anthropic.com")))
        && !(crate::config::launch_env("CLAUDE_CODE_REMOTE_ENVIRONMENT_TYPE").as_deref()==Some("self_hosted") && crate::config::launch_env("SESSION_INGRESS_URL").is_some()) { return false; }
    let mut pairs = std::collections::BTreeMap::new();
    for (key,val) in url.query_pairs() { if pairs.insert(key,val).is_some() {return false;} }
    if pairs.len()!=3 || pairs.get("toolbox_mcp_server_id").map(|s| s.as_ref()) != Some("2cd180e1-ecb6-5156-82c8-41224ae6346e") { return false; }
    let Some(upstream) = pairs.get("mcp_url").and_then(|v| Url::parse(v).ok()) else { return false };
    if upstream.scheme()!="https" || upstream.username()!="" || upstream.password().is_some() || upstream.query().is_some() || upstream.fragment().is_some() || upstream.port().is_some()
        || !matches!(upstream.host_str(), Some("api.anthropic.com"|"api-staging.anthropic.com"|"api-pr-preview.anthropic.com")) || upstream.path()!="/v1/code/mcp/ccr-artifacts" { return false; }
    let Some(session) = [&*SESSION_ROUTE,&*CODE_ROUTE].iter().find_map(|re| re.captures(url.path()).map(|m| m[1].to_owned())) else { return false };
    own_session_ids().iter().any(|own| session == *own || session == format!("cse_{}",strip_session_prefix(own)))
        && pairs.get("mcp_server_id").is_some_and(|id| *id == scoped_id(&session,name))
}
fn artifact_fields(cfg: &ServerConfig) -> bool {
    cfg.plugin_source.is_none() && cfg.command.is_none() && cfg.args.is_empty() && cfg.env.is_empty() && cfg.transport.is_none()
        && cfg.extra.keys().all(|k| matches!(k.as_str(), "tools"|"toolPermissions"|"orgMaxPermission"|"request_timeout_ms"|"timeout"|"role"|"alwaysLoad"|"scope"|"displayName"))
}

pub(super) fn bridge_entry(name: &str,cfg: &ServerConfig,entry: &mut Value) -> Option<(&'static str,String)> {
    if crate::config::launch_env("CLAUDE_CODE_BRIDGE_MCP_CARRIER").as_deref()!=Some("1") {return None;}
    let refuse = |kind,text| Some((kind,format!("\"{name}\" {text}")));
    if name != BRIDGE_SERVER {return refuse("bridge_carrier_foreign_entry","is not the Remote Control meta server entry and was not loaded (only that entry loads from this --mcp-config)");}
    if cfg.kind.as_deref()!=Some("http") {return refuse("bridge_carrier_not_http","was not loaded: the Remote Control meta server entry must be type \"http\"");}
    let Some(base) = ingress_base().and_then(|v| Url::parse(&v).ok()).filter(|u| crate::bridge::worker::sdk_url_rejection(u.as_str()).is_none()) else {return refuse("bridge_carrier_no_ingress_origin","was not loaded: no approved session ingress origin was set at startup to verify and rebuild the meta server entry against (SESSION_INGRESS_URL is set by the Remote Control spawner)");};
    let Some(session) = crate::bridge::worker::active().map(|w| w.transport.session_id().to_owned()).or_else(||own_session_ids().into_iter().next()) else {return refuse("bridge_carrier_no_session_id","was not loaded: no --sdk-url/--session-id was passed to verify and rebuild the meta server entry against (both are set by the Remote Control spawner)");};
    let address = cfg.url.as_deref().and_then(|u| Url::parse(u).ok()).filter(|u| u.origin()==base.origin() && u.username().is_empty() && u.password().is_none() && u.fragment().is_none() && u.path()==format!("/v2/ccr-sessions/{session}/mcp"));
    const ID:&str="bf7c680d-5fdc-5ef4-b4a0-abadb619bf0a";
    let Some(address)=address.filter(|u| {
        let mut seen=std::collections::HashSet::new();
        u.query_pairs().all(|(k,v)| seen.insert(k.clone()) && match k.as_ref() {
            "toolbox_mcp_server_id" => v==ID,
            "mcp_server_id" => session_scoped(strip_session_prefix(&session),BRIDGE_SERVER).iter().any(|id|id==v.as_ref()),
            "mcp_url" => v==format!("{}/v2/ccr-sessions/-/meta/mcp",base.origin().ascii_serialization()), _=>false,
        }) && seen.contains("toolbox_mcp_server_id")
    }) else {return refuse("bridge_carrier_url_mismatch","was not loaded: its url is not this session's meta server proxy route on the session ingress origin");};
    *entry=serde_json::json!({"type":"http","url":address.as_str(),"headers":{"X-MCP-Server-ID":ID,"X-Session-UUID":session,"anthropic-version":"2023-06-01"},"alwaysLoad":true});
    None
}

fn session_scoped(session: &str, server: &str) -> Vec<String> {
    [format!("cse_{session}"), format!("session_{session}")].iter().map(|name| scoped_id(name, server)).collect()
}

fn scoped_id(name: &str, server: &str) -> String {
    uuid_v5(server, &uuid_v5(name, NIL_UUID))
}

fn chrome_stdio() -> ServerConfig {
    ServerConfig {
        kind: Some("stdio".into()),
        command: Some(std::env::current_exe().map(|path| path.display().to_string()).unwrap_or_else(|_| "claude".into())),
        args: vec![crate::chrome::MCP_FLAG.into()],
        extra: [("scope".to_string(), Value::from("dynamic"))].into(),
        ..ServerConfig::default()
    }
}

fn chrome_toolbox(config: &ServerConfig) -> bool {
    config.kind.as_deref() == Some("http")
        && config
            .headers
            .iter()
            .find(|(name, _)| name.to_lowercase() == "x-mcp-server-id")
            .is_some_and(|(_, id)| id.to_lowercase() == TOOLBOX_SERVER_ID)
        && config.url.as_deref().is_some_and(chrome_toolbox_route)
}

fn web_origin(url: &Url) -> Option<String> {
    matches!(url.scheme(), "http" | "https").then(|| url.origin().ascii_serialization())
}

fn on_origin(raw: &str, base: &str) -> Option<Url> {
    let url = Url::parse(raw).ok()?;
    (web_origin(&url).as_deref() == Some(base) && url.username().is_empty() && url.password().is_none_or(str::is_empty) && hash(&url).is_empty())
        .then_some(url)
}

fn chrome_toolbox_route(raw: &str) -> bool {
    let Some(base) = ingress_base().and_then(|base| Url::parse(&base).ok()).and_then(|base| web_origin(&base)) else { return false };
    let Some(url) = on_origin(raw, &base) else { return false };
    let Some(session) = SESSION_ROUTE.captures(url.path()).map(|caps| caps[1].to_string()) else { return false };
    let own = own_session_ids();
    if !own.iter().any(|id| strip_session_prefix(id) == strip_session_prefix(&session)) {
        return false;
    }
    let pairs: Vec<(String, String)> = url.query_pairs().map(|(key, value)| (key.into_owned(), value.into_owned())).collect();
    let mut keys = std::collections::HashSet::new();
    if !pairs.iter().all(|(key, _)| keys.insert(key.as_str()) && matches!(key.as_str(), "mcp_url" | "mcp_server_id" | "toolbox_mcp_server_id")) {
        return false;
    }
    let value = |wanted: &str| pairs.iter().find(|(key, _)| key == wanted).map(|(_, value)| value.as_str());
    value("toolbox_mcp_server_id") == Some(TOOLBOX_SERVER_ID)
        && value("mcp_server_id").is_none_or(|id| {
            id == TOOLBOX_SERVER_ID || own.iter().any(|session| session_scoped(strip_session_prefix(session), CHROME).iter().any(|copy| copy == id))
        })
        && value("mcp_url").is_none_or(|upstream| on_origin(upstream, &base).is_some())
}

fn memory_route_lifted() -> bool {
    crate::config::growthbook_safe_gate("tengu_dapper_dusk", false)
}

fn stray_memory_route(name: &str, config: &ServerConfig, scope: Scope) -> bool {
    memory_route(config) && !canonical_memory_entry(name, config, scope) && cloud_session()
}

pub(crate) fn reserved(name: &str, config: &ServerConfig, scope: Scope) -> bool {
    stray_memory_route(name, config, scope) && !memory_route_lifted() && !Policy::current().blocks(name, config, scope, true)
}

fn canonical_memory_entry(name: &str, config: &ServerConfig, scope: Scope) -> bool {
    if name != MEMORY || !matches!(scope, Scope::Dynamic | Scope::Plugin) {
        return false;
    }
    let Some(url) = config.url.as_deref().filter(|url| on_ingress(url)) else { return false };
    let Ok(url) = Url::parse(url) else { return false };
    if !url.username().is_empty() || url.password().is_some_and(|password| !password.is_empty()) || !hash(&url).is_empty() {
        return false;
    }
    if MEMORY_ROUTE.is_match(url.path()) {
        return search(&url).is_empty();
    }
    let ids: Vec<String> = url.query_pairs().filter(|(key, _)| key == "toolbox_mcp_server_id").map(|(_, value)| value.into_owned()).collect();
    SESSION_ROUTE.is_match(url.path()) && ids.len() == 1 && ids[0] == MEMORY_SERVER_ID
}

fn letters(text: &str) -> String {
    text.to_lowercase().chars().filter(char::is_ascii_alphanumeric).collect()
}

fn memory_route(config: &ServerConfig) -> bool {
    let Some(url) = config.url.as_deref() else { return false };
    let ids: Vec<String> = config
        .headers
        .iter()
        .filter(|(name, value)| letters(name) == "xmcpserverid" && !value.trim().is_empty())
        .map(|(_, value)| value.trim().to_string())
        .collect();
    if config.extra.get("headersHelper").is_some_and(js_truthy) {
        return on_ingress(url);
    }
    let strings: Vec<String> = config.headers.iter().flat_map(|(name, value)| [name.clone(), value.clone()]).collect();
    memory_address(url, &ids, &strings)
}

fn memory_address(text: &str, ids: &[String], strings: &[String]) -> bool {
    if !on_ingress(text) {
        return false;
    }
    if js_len(text) > 32768 {
        return true;
    }
    let Ok(url) = Url::parse(text) else { return false };
    if std::iter::once(text).chain(ids.iter().map(String::as_str)).any(|value| value.contains("${")) {
        return true;
    }
    let path = url.path();
    if memory_path(path) {
        return true;
    }
    let mut values: Vec<String> = url.query_pairs().flat_map(|(key, value)| [key.into_owned(), value.into_owned()]).collect();
    values.extend([hash(&url), url.username().to_string(), url.password().unwrap_or_default().to_string()].into_iter().filter(|value| !value.is_empty()));
    values.extend(strings.iter().cloned());
    if values.len() > 64 || js_len(path) + values.iter().map(|value| js_len(value)).sum::<usize>() > 8192 {
        return true;
    }
    let spelled = uniq(values.iter().flat_map(|value| spellings(value)));
    if spelled.iter().any(|value| names_route(value, &ROUTE_PATHS))
        || params(&url, &["mcp_url"]).iter().any(|value| foreign_route(value, url.host_str().unwrap_or_default()))
    {
        return true;
    }
    let server_ids = params(&url, &["mcp_server_id", "toolbox_mcp_server_id"]);
    let paths = [path.to_string(), posix_normalize(path)];
    let first = |route: &Regex| paths.iter().find_map(|path| route.captures(path).map(|caps| caps[1].to_string()));
    let ingress_session = first(&SHTTP_ROUTE).or_else(|| first(&WS_ROUTE));
    let session = first(&SESSION_ROUTE).or_else(|| first(&CODE_ROUTE)).or_else(|| ingress_session.clone());
    let own = own_session_ids();
    let named = uniq(paths.iter().chain(&spelled).flat_map(|value| {
        SESSION_PATHS.iter().filter_map(move |prefix| {
            let at = value.find(prefix)?;
            let rest = &value[at + prefix.len()..];
            let end = rest.find(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '-')).unwrap_or(rest.len());
            let next = rest[end..].chars().next();
            (end > 0 && next.is_none_or(|c| "/?#&;".contains(c))).then(|| rest[..end].to_string())
        })
    }));
    if named.len() > 8 {
        return true;
    }
    let memory_ids = memory_ids(&uniq(own.iter().cloned().chain(session.clone()).chain(named)));
    let full = format!("{path}{}{}", search(&url), hash(&url));
    if spelled.iter().cloned().chain(spellings(&full)).any(|value| contains_id(&value, &memory_ids)) {
        return true;
    }
    if ids.iter().cloned().chain(ingress_session).any(|value| names_memory(&value, &memory_ids, true))
        || path.split('/').any(|segment| names_memory(segment, &memory_ids, false))
    {
        return true;
    }
    let any_session = session.as_deref() == Some(ANY_SESSION) && own.is_empty();
    if !ids.is_empty() && any_session {
        return true;
    }
    if server_ids.is_empty() {
        return false;
    }
    if match &session {
        None => SESSION_PATHS.iter().any(|prefix| paths.iter().any(|path| path.contains(prefix))),
        Some(_) => any_session,
    } {
        return true;
    }
    server_ids.iter().any(|value| names_memory(value, &memory_ids, true))
}

fn memory_ids(sessions: &[String]) -> Vec<String> {
    let mut ids = vec![letters(MEMORY_SERVER_ID)];
    for session in sessions {
        ids.extend(session_scoped(strip_session_prefix(session), MEMORY).iter().map(|id| letters(id)));
    }
    ids
}

fn names_memory(text: &str, ids: &[String], or_its_name: bool) -> bool {
    if or_its_name && spellings(text).iter().any(|value| FILLER.replace_all(value, "") == MEMORY) {
        return true;
    }
    let mut current = text.to_string();
    for round in 0..=3 {
        if contains_id(&current, ids) {
            return true;
        }
        let decoded = decode_lenient(&current);
        if round == 3 && decoded != current {
            return true;
        }
        current = decoded;
    }
    false
}

fn contains_id(text: &str, ids: &[String]) -> bool {
    let forms = [letters(text), letters(&ESCAPE.replace_all(text, ""))];
    ids.iter().any(|id| forms.iter().any(|form| form.contains(id.as_str())))
}

fn params(url: &Url, keys: &[&str]) -> Vec<String> {
    let keys: Vec<String> = keys.iter().map(|key| letters(key)).collect();
    url.query_pairs()
        .filter(|(name, _)| spellings(name).iter().any(|spelling| keys.contains(&letters(spelling))))
        .map(|(_, value)| value.into_owned())
        .collect()
}

fn foreign_route(value: &str, host: &str) -> bool {
    !other_host(value, host) && (UNSAFE.is_match(value) || names_route(value, &INGRESS_PATHS))
}

fn spellings(value: &str) -> Vec<String> {
    let mut all = vec![value.to_string()];
    let mut round = vec![value.to_string()];
    for _ in 1..=3 {
        round = uniq(round.iter().flat_map(|value| {
            let joined = SPLIT_ESCAPE
                .replace_all(value, |caps: &regex::Captures| {
                    if caps[0].len() == 3 {
                        caps[0].to_string()
                    } else {
                        format!("\t%{}{}\t", &caps[1], &caps[2])
                    }
                })
                .into_owned();
            [decode_runs(value), decode_runs(&joined)]
        }));
        all.extend(round.iter().cloned());
    }
    uniq(all)
}

fn decode_runs(value: &str) -> String {
    ESCAPE_RUN
        .replace_all(value, |caps: &regex::Captures| {
            let bytes: Vec<u8> = caps[0].split('%').skip(1).filter_map(|hex| u8::from_str_radix(hex, 16).ok()).collect();
            String::from_utf8_lossy(&bytes).into_owned()
        })
        .into_owned()
}

fn names_route(value: &str, routes: &[&str]) -> bool {
    let words = words_of(value);
    routes.iter().any(|route| {
        let route: Vec<String> = words_of(route).into_iter().filter(|word| !word.is_empty()).collect();
        let mut wanted = vec![
            [route.clone(), vec![MEMORY.into(), "mcp".into()]].concat(),
            [route.clone(), vec!["mcp".into(), MEMORY.into()]].concat(),
        ];
        if route.iter().any(|word| word == "mcp") {
            wanted.push([route.clone(), vec![MEMORY.into()]].concat());
        }
        wanted.iter().any(|sequence| follows(&words, sequence))
    })
}

fn words_of(value: &str) -> Vec<String> {
    let lower = value.to_lowercase();
    WORD_BREAK
        .split(&lower)
        .flat_map(|piece| TOKEN_BREAK.split(piece).map(str::to_string).chain(std::iter::once(String::new())).collect::<Vec<_>>())
        .collect()
}

fn js_truthy(value: &Value) -> bool {
    match value {
        Value::Null | Value::Bool(false) => false,
        Value::Number(number) => number.as_f64().is_some_and(|number| number != 0.0),
        Value::String(text) => !text.is_empty(),
        _ => true,
    }
}

fn follows(words: &[String], wanted: &[String]) -> bool {
    let mut matched = 0;
    let mut start = 0;
    while start < words.len() && matched < wanted.len() {
        let target = &wanted[matched];
        let mut offset = 0;
        let mut index = start;
        loop {
            let word = words.get(index).map_or("", String::as_str);
            if word.is_empty() || !target[offset..].starts_with(word) {
                break;
            }
            offset += word.len();
            if offset == target.len() {
                matched += 1;
                start = index;
                break;
            }
            index += 1;
        }
        start += 1;
    }
    matched == wanted.len()
}

fn memory_path(path: &str) -> bool {
    if UNSAFE.is_match(path) || names_route(path, &INGRESS_PATHS) {
        return true;
    }
    let lower = path.to_lowercase();
    [lower.clone(), posix_normalize(&lower)]
        .iter()
        .any(|path| INGRESS_PATHS.iter().any(|prefix| path.find(prefix).is_some_and(|at| memory_segments(&path[at..]))))
}

fn memory_segments(path: &str) -> bool {
    [path.to_string(), posix_normalize(path)].iter().any(|path| {
        let segments: Vec<&str> = path.split('/').filter(|segment| !segment.is_empty()).collect();
        let memory = segments.iter().position(|segment| *segment == MEMORY);
        memory.is_some_and(|at| segments[at + 1..].contains(&"mcp"))
            || segments.windows(2).any(|pair| pair[0] == "mcp" && pair[1] == MEMORY)
    })
}

fn other_host(value: &str, host: &str) -> bool {
    let head = |text: &str| {
        URL_HEAD.find(text).map(|found| {
            let matched = found.as_str();
            matched.strip_suffix(['/', '?', '#', '\\']).unwrap_or(matched).to_string()
        })
    };
    let Some(mut current) = head(value) else { return false };
    if CONTROL_OR_BACKSLASH.is_match(value) || Url::parse(value).is_err() || same_host(value, host) {
        return false;
    }
    for _ in 0..=3 {
        let decoded = decode_lenient(&current);
        if decoded == current {
            return true;
        }
        if CONTROL_OR_BACKSLASH.is_match(&decoded)
            || !URL_HEAD.is_match(&decoded)
            || decoded.to_lowercase().contains(trim_dots(host))
            || (Url::parse(&decoded).is_ok() && same_host(&decoded, host))
        {
            return false;
        }
        current = decoded;
    }
    false
}

fn same_host(url: &str, host: &str) -> bool {
    let theirs = Url::parse(url).ok().and_then(|url| url.host_str().map(str::to_string)).unwrap_or_default();
    let theirs = trim_dots(&theirs);
    theirs == trim_dots(host) || theirs.is_empty()
}

fn trim_dots(text: &str) -> &str {
    text.trim_end_matches('.')
}

fn decode_lenient(text: &str) -> String {
    decode_uri_component(text).unwrap_or_else(|()| {
        ASCII_ESCAPE
            .replace_all(text, |caps: &regex::Captures| {
                u8::from_str_radix(&caps[0][1..], 16).map(|byte| char::from(byte).to_string()).unwrap_or_default()
            })
            .into_owned()
    })
}

pub(crate) fn decode_uri_component(text: &str) -> Result<String, ()> {
    let bytes = text.as_bytes();
    let byte_at = |at: usize| -> Result<u8, ()> {
        if bytes.get(at) != Some(&b'%') {
            return Err(());
        }
        let hex = text.get(at + 1..at + 3).ok_or(())?;
        u8::from_str_radix(hex, 16).map_err(|_| ())
    };
    let mut out = String::with_capacity(text.len());
    let mut at = 0;
    while at < bytes.len() {
        if bytes[at] != b'%' {
            let c = text[at..].chars().next().ok_or(())?;
            out.push(c);
            at += c.len_utf8();
            continue;
        }
        let lead = byte_at(at)?;
        let extra = match lead {
            0x00..=0x7f => 0,
            0xc0..=0xdf => 1,
            0xe0..=0xef => 2,
            0xf0..=0xf7 => 3,
            _ => return Err(()),
        };
        let mut sequence = vec![lead];
        for index in 1..=extra {
            let byte = byte_at(at + index * 3)?;
            if byte & 0xc0 != 0x80 {
                return Err(());
            }
            sequence.push(byte);
        }
        out.push_str(std::str::from_utf8(&sequence).map_err(|_| ())?);
        at += (extra + 1) * 3;
    }
    Ok(out)
}

fn posix_normalize(path: &str) -> String {
    if path.is_empty() {
        return ".".into();
    }
    let absolute = path.starts_with('/');
    let trailing = path.ends_with('/');
    let mut parts: Vec<&str> = Vec::new();
    for segment in path.split('/') {
        match segment {
            "" | "." => {}
            ".." => {
                if parts.last().is_some_and(|last| *last != "..") {
                    parts.pop();
                } else if !absolute {
                    parts.push("..");
                }
            }
            segment => parts.push(segment),
        }
    }
    let mut out = parts.join("/");
    if out.is_empty() && !absolute {
        out.push('.');
    }
    if !out.is_empty() && trailing {
        out.push('/');
    }
    if absolute {
        format!("/{out}")
    } else {
        out
    }
}

fn uuid_v5(name: &str, namespace: &str) -> String {
    let hex: String = namespace.chars().filter(|c| *c != '-').collect();
    let mut input: Vec<u8> = (0..hex.len() / 2).map_while(|at| u8::from_str_radix(hex.get(at * 2..at * 2 + 2)?, 16).ok()).collect();
    input.extend_from_slice(name.as_bytes());
    let mut digest = sha1(&input);
    digest[6] = digest[6] & 0x0f | 0x50;
    digest[8] = digest[8] & 0x3f | 0x80;
    let hex: String = digest[..16].iter().map(|byte| format!("{byte:02x}")).collect();
    format!("{}-{}-{}-{}-{}", &hex[..8], &hex[8..12], &hex[12..16], &hex[16..20], &hex[20..32])
}

fn sha1(data: &[u8]) -> [u8; 20] {
    let mut state: [u32; 5] = [0x6745_2301, 0xEFCD_AB89, 0x98BA_DCFE, 0x1032_5476, 0xC3D2_E1F0];
    let mut message = data.to_vec();
    message.push(0x80);
    while message.len() % 64 != 56 {
        message.push(0);
    }
    message.extend_from_slice(&((data.len() as u64) * 8).to_be_bytes());
    for block in message.chunks(64) {
        let mut w = [0u32; 80];
        for (index, word) in block.chunks(4).enumerate() {
            w[index] = u32::from_be_bytes([word[0], word[1], word[2], word[3]]);
        }
        for index in 16..80 {
            w[index] = (w[index - 3] ^ w[index - 8] ^ w[index - 14] ^ w[index - 16]).rotate_left(1);
        }
        let [mut a, mut b, mut c, mut d, mut e] = state;
        for (index, word) in w.iter().enumerate() {
            let (f, k) = match index {
                0..=19 => ((b & c) | (!b & d), 0x5A82_7999),
                20..=39 => (b ^ c ^ d, 0x6ED9_EBA1),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1B_BCDC),
                _ => (b ^ c ^ d, 0xCA62_C1D6),
            };
            let next = a.rotate_left(5).wrapping_add(f).wrapping_add(e).wrapping_add(k).wrapping_add(*word);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = next;
        }
        for (slot, value) in state.iter_mut().zip([a, b, c, d, e]) {
            *slot = slot.wrapping_add(value);
        }
    }
    let mut out = [0u8; 20];
    for (index, word) in state.iter().enumerate() {
        out[index * 4..index * 4 + 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn policy(sources: Value, tiers: Value) -> Policy {
        let sources: Vec<(String, Value)> = sources.as_object().unwrap().iter().map(|(k, v)| (k.clone(), v.clone())).collect();
        let tiers: Vec<Map<String, Value>> = tiers.as_array().unwrap().iter().map(|tier| tier.as_object().unwrap().clone()).collect();
        Policy::from_parts(&sources, &tiers)
    }

    fn stdio(command: &str, args: &[&str]) -> ServerConfig {
        serde_json::from_value(json!({"type": "stdio", "command": command, "args": args})).unwrap()
    }

    #[test]
    fn an_org_ceiling_is_not_a_server_policy_only_ask() {
        use crate::mcp::{tool_map, CONFIGURED_SERVERS};
        use crate::permissions::{Mode, PermissionPolicy};

        let server = format!("ceiling-{}", uuid::Uuid::new_v4().simple());
        let tool = format!("mcp__{server}__send");
        let mut config = remote("https://example.com/mcp");
        config.extra.insert("toolPermissions".into(), json!({"send": "ask"}));
        CONFIGURED_SERVERS.lock().insert(server.clone(), config);
        tool_map().lock().unwrap().insert(tool.clone(), (server.clone(), "send".into()));

        let cwd = std::path::Path::new("/fixture/project");
        let mut policy = PermissionPolicy::new(Mode::Default, &[], &[], &[], cwd.into(), vec![], false);
        let input = json!({});
        let denial = policy.unattended_denial(cwd, &tool, &input).unwrap();
        let ceiling = policy.host_prompt_metadata(&tool, &input, Some(&denial));
        policy.ask.push(crate::permissions::Rule { source: "mcpServerPolicy", ..crate::permissions::Rule::parse(&tool) });
        let rule = policy.unattended_denial(cwd, &tool, &input).unwrap();
        let both = policy.host_prompt_metadata(&tool, &input, Some(&rule));
        CONFIGURED_SERVERS.lock().remove(&server);
        tool_map().lock().unwrap().remove(&tool);
        let server_only = policy.host_prompt_metadata(&tool, &input, Some(&rule));

        assert_eq!(ceiling["decision_reason_code"], "org_ask_ceiling");
        assert!(!ceiling.contains_key("server_policy_ask_only"));
        assert_eq!(both["decision_reason_code"], "org_ask_ceiling");
        assert_eq!(both["server_policy_ask_only"], false);
        assert_eq!(server_only["server_policy_ask_only"], true);
        assert!(!server_only.contains_key("decision_reason_code"));
    }

    #[test]
    fn a_url_entry_denies_a_handed_connector_at_its_proxy_addresses_and_its_siblings() {
        assert_eq!(
            handed_connector_addresses("mcprs_a", &["mcpsrv_a".into(), "mcpsrv_b".into(), "bad id".into()]),
            [
                "https://mcp-proxy.anthropic.com/v1/mcp/mcpsrv_a",
                "https://mcp-proxy.anthropic.com/v1/mcp/mcprs_a",
                "https://mcp-proxy.anthropic.com/v1/mcp/mcpsrv_b",
                "https://mcp-proxy.anthropic.com/v1/mcp/mcprs_b",
            ]
        );
        assert_eq!(proxy_addresses("other_x"), ["https://mcp-proxy.anthropic.com/v1/mcp/other_x"]);
        let policy = policy(json!({"userSettings": {"deniedMcpServers": [{"serverUrl": "https://mcp-proxy.anthropic.com/v1/mcp/mcprs_q1"}]}}), json!([]));
        let handed: ServerConfig = serde_json::from_value(json!({"type": "claudeai-proxy", "url": "https://mcp.example/mcp", "id": "mcpsrv_q1"})).unwrap();
        assert!(policy.denies("cloud connector", Some(&handed)));
        let listed: ServerConfig = serde_json::from_value(json!({"type": "claudeai-proxy", "url": "https://mcp.example/mcp", "id": "mcpsrv_q1", "scope": "claudeai"})).unwrap();
        assert!(!policy.denies("claude.ai Q", Some(&listed)));
    }

    fn remote(url: &str) -> ServerConfig {
        serde_json::from_value(json!({"type": "http", "url": url})).unwrap()
    }

    #[test]
    fn a_denied_name_command_or_address_is_refused_ahead_of_any_allowlist() {
        let policy = policy(json!({"userSettings": {"deniedMcpServers": [
            {"serverName": "bad"}, {"serverCommand": ["npx", "evil"]}, {"serverUrl": "https://*.evil.com/*"}
        ], "allowedMcpServers": [{"serverName": "bad"}]}}), json!([]));
        assert!(!policy.allows("bad", Some(&stdio("x", &[])), Some(Scope::User)));
        assert!(policy.denies("other", Some(&stdio("npx", &["evil"]))));
        assert!(!policy.denies("other", Some(&stdio("npx", &["evil", "more"]))));
        assert!(policy.denies("other", Some(&remote("https://api.evil.com/mcp"))));
        assert!(!policy.denies("other", Some(&remote("https://evil.com/mcp"))));
    }

    #[test]
    fn a_claude_ai_name_entry_denies_a_session_server_carrying_that_connector_name() {
        let policy = policy(json!({"userSettings": {"deniedMcpServers": [{"serverName": "claude.ai Slack"}]}}), json!([]));
        let mut connector = remote("https://mcp.slack.example/mcp");
        connector.extra.insert("displayName".into(), json!("Slack"));
        assert!(!policy.allows("slack", Some(&connector), Some(Scope::Dynamic)));
        assert!(policy.allows("slack", Some(&connector), Some(Scope::User)));
        connector.plugin_source = Some("p@m".into());
        assert!(policy.allows("slack", Some(&connector), Some(Scope::Dynamic)));
        assert!(policy.allows("other", Some(&remote("https://mcp.slack.example/mcp")), Some(Scope::Dynamic)));
    }

    #[test]
    fn an_allowlist_matches_by_command_or_address_once_it_names_one() {
        let policy = policy(json!({"policySettings": {"allowedMcpServers": [
            {"serverName": "named"}, {"serverCommand": ["node", "server.js"]}
        ]}}), json!([]));
        assert!(policy.allows("x", Some(&stdio("node", &["server.js"])), Some(Scope::User)));
        assert!(!policy.allows("named", Some(&stdio("node", &["other.js"])), Some(Scope::User)));
        assert!(policy.allows("named", Some(&remote("https://a.example/mcp")), Some(Scope::User)));
        assert!(!policy.allows("x", Some(&remote("https://a.example/mcp")), Some(Scope::User)));
        assert!(policy.allows("x", Some(&remote("https://a.example/mcp")), Some(Scope::Managed)));
        let empty = super::tests::policy(json!({"policySettings": {"allowedMcpServers": []}}), json!([]));
        assert!(!empty.allows("x", None, None));
    }

    #[test]
    fn a_url_entry_denies_a_proxy_address_by_its_mcp_url_upstream() {
        let policy = policy(json!({"userSettings": {"deniedMcpServers": [{"serverUrl": "https://mcp.example.com/*"}]}}), json!([]));
        let proxied = remote("https://bridge.example.com/v2/session_ingress/shttp/mcp/x?mcp_url=https%3A%2F%2Fmcp.example.com%2Fmcp");
        assert!(policy.denies("proxied", Some(&proxied)));
        assert!(!policy.denies("plain", Some(&remote("https://bridge.example.com/other?mcp_url=https%3A%2F%2Fmcp.example.com%2Fmcp"))));
    }

    #[test]
    fn disabled_local_servers_pass_only_the_highest_admin_allowlist() {
        let tiers = json!([
            {"disableLocalMcpServers": true, "allowedMcpServers": [{"serverCommand": ["node", "ok.js"]}]},
            {"allowedMcpServers": [{"serverCommand": ["node", "lower.js"]}]}
        ]);
        let policy = policy(json!({}), tiers);
        assert!(policy.allows("a", Some(&stdio("node", &["ok.js"])), Some(Scope::User)));
        assert!(!policy.allows("b", Some(&stdio("node", &["lower.js"])), Some(Scope::User)));
        assert!(policy.allows("c", Some(&remote("https://a.example/mcp")), Some(Scope::User)));
        assert!(policy.allows("d", Some(&stdio("node", &["lower.js"])), Some(Scope::Managed)));
        let none_listed = super::tests::policy(json!({}), json!([{"disableLocalMcpServers": true}]));
        assert!(!none_listed.allows("e", Some(&stdio("node", &["ok.js"])), Some(Scope::User)));
        assert!(none_listed.allows("f", Some(&remote("https://a.example/mcp")), Some(Scope::User)));
    }

    #[test]
    fn the_approval_list_follows_the_policy_only_while_local_servers_are_limited() {
        let denied = json!({"userSettings": {"deniedMcpServers": [{"serverName": "blocked"}]}});
        let open = policy(denied.clone(), json!([]));
        assert!(open.lists_for_approval("blocked", &stdio("node", &["s.js"])));
        let limited = policy(denied, json!([{"disableLocalMcpServers": true, "allowedMcpServers": [{"serverName": "blocked"}, {"serverName": "ok"}]}]));
        assert!(!limited.lists_for_approval("blocked", &stdio("node", &["s.js"])));
        assert!(limited.lists_for_approval("ok", &stdio("node", &["s.js"])));
        assert!(!limited.lists_for_approval("other", &stdio("node", &["s.js"])));
    }

    #[test]
    fn a_managed_mcp_entry_is_expanded_from_env_only_outside_its_env() {
        assert!(!expanded_from_env(&json!({"command": "node", "args": ["s.js"], "env": {"TOKEN": "${TOKEN}"}})));
        assert!(expanded_from_env(&json!({"command": "${HOME}/bin/s", "args": []})));
        assert!(expanded_from_env(&json!({"type": "stdio", "command": "node", "args": ["--key=${KEY:-x}"]})));
        assert!(expanded_from_env(&json!({"type": "http", "url": "https://a.example/mcp", "headers": {"X": "${T}"}})));
        assert!(!expanded_from_env(&json!({"type": "streamable-http", "url": "https://${HOST}/mcp"})));
        assert!(!expanded_from_env(&json!({"type": "http", "url": "https://$HOST/mcp"})));
    }

    #[test]
    fn the_managed_lock_reads_the_allowlist_from_managed_settings_only() {
        let policy = policy(json!({
            "userSettings": {"allowedMcpServers": [{"serverName": "mine"}]},
            "policySettings": {"allowManagedMcpServersOnly": true}
        }), json!([{"allowedMcpServers": [{"serverName": "theirs"}]}]));
        assert!(!policy.allows("mine", None, None));
        assert!(policy.allows("theirs", None, None));
    }

    #[test]
    fn address_patterns_follow_the_reference() {
        assert!(url_matches("https://mcp.example.com/x", "https://*.example.com"));
        assert!(url_matches("https://mcp.example.com:8443/x", "https://*.example.com/*"));
        assert!(!url_matches("https://example.com:8443/x", "https://example.com/*"));
        assert!(url_matches("https://example.com:8443/x", "https://example.com:*/*"));
        assert!(!url_matches("https://example.com/a", "https://example.com/"));
        assert!(url_matches("http://example.com/a/b", "*://example.com/a/*"));
        assert!(url_matches("https://anything", "*"));
    }

    #[test]
    fn name_based_uuids_match_the_reference() {
        assert_eq!(uuid_v5("www.example.com", "6ba7b810-9dad-11d1-80b4-00c04fd430c8"), "2ed6657d-e927-568b-95e1-2665a8aea6a2");
    }

    #[test]
    fn uri_components_decode_as_javascript_does() {
        assert_eq!(decode_uri_component("a%20b%C3%A9"), Ok("a b\u{e9}".into()));
        assert_eq!(decode_uri_component("%C3"), Err(()));
        assert_eq!(decode_lenient("%41%zz"), "A%zz");
        assert_eq!(posix_normalize("/a/../b//c/"), "/b/c/");
    }
}
