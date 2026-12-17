use crate::util::ValueExt;
use std::collections::{BTreeMap, HashSet};
use std::sync::LazyLock;

use parking_lot::Mutex;
use regex::Regex;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use super::{modern, policy, resources, RpcError, SharedClient};

pub(crate) const EXTENSION: &str = "io.modelcontextprotocol/skills";

const MAX_SKILLS: usize = 100;
const MAX_PAGES: usize = 20;
const SAMPLES: usize = 20;
const LIST_BYTES: usize = 524_288;
const MAX_RESOURCES: usize = 512;
const MAX_SKILL_BYTES: u64 = 16_777_216;
const MAX_URI_BYTES: usize = 2048;
const MAX_SKILL_MD: u64 = 1_000_000;
const MAX_FRONTMATTER: usize = 4 * 65_536;
const MAX_FRONTMATTER_DEPTH: usize = 64;
const MAX_HEADER: usize = 65_536;
const MAX_DISPLAY_NAME: usize = 512;
const SYNCED_NAMESPACE: &str = "anthropic-skills";

pub(crate) const OFF_FOR_CONNECTORS: &str = "The skills of connectors are turned off for now.";
pub(crate) const OFF_BY_MANAGED_KEY: &str = "Managed settings turn off the skills of MCP servers that this app connects to directly. Only an administrator can change that.";
pub(crate) const OFF_BY_PLAN: &str = "On the Team and Enterprise plans, this app uses the skills of an MCP server that it connects to directly only if managed settings turn them on. Only an administrator can change that.";
pub(crate) const OFF_BY_COMPLIANCE: &str = "The organization's policy does not allow the skills of MCP servers that this app connects to directly.";
pub(crate) const OFF_WITHOUT_POLICY: &str = "This app has not received the organization's policy, so it uses no skill of an MCP server that it connects to directly.";
pub(crate) const OFF_BY_LOCK: &str = "Managed settings allow the skills of an MCP server only if a plugin or the organization provides the server. Only an administrator can change that.";

const RECONNECT_TO_REFRESH: &str = "Reconnect the server from /mcp to refresh its skills.";
const TRY_AGAIN: &str = "Try invoking it again, or reconnect the server from /mcp.";
const SERVER_PROBLEM: &str = "This is a problem with the server; retrying will not help until the server's owner fixes it.";

#[derive(Clone, Copy, Debug)]
struct Placement {
    behind_gateway: bool,
    at_proxy: bool,
    plugin: bool,
    scope: policy::Scope,
}

impl Placement {
    fn of(server: &str) -> Placement {
        let config = super::server_config(server).unwrap_or_default();
        let scope = super::scope_of(server);
        let plugin = config.plugin_source.is_some();
        let proxy = config.transport_name() == "claudeai-proxy";
        let dynamic = scope == policy::Scope::Dynamic && !plugin;
        Placement {
            behind_gateway: proxy && (scope == policy::Scope::ClaudeAi || dynamic),
            at_proxy: proxy
                || config.url.as_deref().is_some_and(at_proxy_url)
                || dynamic && org_connector_name(server),
            plugin,
            scope,
        }
    }
}

fn at_proxy_url(url: &str) -> bool {
    match reqwest::Url::parse(url) {
        Ok(url) => url.host_str() == Some("mcp-proxy.anthropic.com"),
        Err(_) => true,
    }
}

fn org_connector_name(server: &str) -> bool {
    let folded = format!("{}_", folded_name(server));
    folded.starts_with("org_connector_") || folded.starts_with("orgconnector_")
}

fn folded_name(server: &str) -> String {
    let lower = name_prefix(server).to_lowercase();
    let mut out = String::with_capacity(lower.len());
    for c in lower.chars() {
        let c = if c == '-' { '_' } else { c };
        if !(c == '_' && out.ends_with('_')) {
            out.push(c);
        }
    }
    out.trim_matches('_').to_string()
}

#[derive(Clone, Debug, Default)]
struct Facts {
    connectors_on: bool,
    managed_off: bool,
    plan: Option<String>,
    managed_on: bool,
    verdict_absent: bool,
    taints_settled: bool,
    regulated: bool,
    feedback_denied: bool,
    plugin_only: bool,
}

impl Facts {
    fn current() -> Facts {
        let sources = crate::config::settings_sources();
        let policy_slot = sources.iter().find(|(source, _)| source == "policySettings").map(|(_, value)| value);
        let slot_key = |key: &str| policy_slot.and_then(|slot| slot.get(key));
        let managed_off = slot_key("disableDirectMcpSkills") == Some(&Value::Bool(true))
            || crate::managed_settings::admin_tiers()
                .iter()
                .any(|tier| tier.get("disableDirectMcpSkills") == Some(&Value::Bool(true)));
        let plugin_only = match slot_key("strictPluginOnlyCustomization") {
            Some(Value::Bool(on)) => *on,
            Some(Value::Array(surfaces)) => surfaces.iter().any(|surface| surface == "skills"),
            _ => false,
        };
        Facts {
            connectors_on: crate::config::growthbook_feature("tengu_encapsulated_sphinx") == Some(Value::Bool(true)),
            managed_off,
            plan: crate::mcp_login::connectors::plan(),
            managed_on: slot_key("disableDirectMcpSkills") == Some(&Value::Bool(false)),
            verdict_absent: crate::policy_limits::verdict_absent(),
            taints_settled: crate::policy_limits::has_verdict(),
            regulated: crate::policy_limits::tainted("hipaa") || crate::policy_limits::tainted("zdr"),
            feedback_denied: crate::policy_limits::deny_kind("allow_product_feedback")
                == Some(crate::policy_limits::DenyKind::OrgDenied),
            plugin_only,
        }
    }
}

fn refusal_from(placement: Placement, facts: &Facts) -> Option<&'static str> {
    if (placement.behind_gateway || placement.at_proxy) && !facts.connectors_on {
        return Some(OFF_FOR_CONNECTORS);
    }
    if placement.behind_gateway {
        return None;
    }
    if facts.managed_off {
        return Some(OFF_BY_MANAGED_KEY);
    }
    let plan = facts.plan.as_deref();
    if matches!(plan, Some("team" | "enterprise")) && !facts.managed_on {
        return Some(OFF_BY_PLAN);
    }
    let received = !facts.verdict_absent && (matches!(plan, Some("pro" | "max")) || facts.taints_settled);
    if facts.regulated {
        return Some(OFF_BY_COMPLIANCE);
    }
    if !received {
        return Some(OFF_WITHOUT_POLICY);
    }
    if plan.is_none() && facts.feedback_denied {
        return Some(OFF_BY_COMPLIANCE);
    }
    if facts.plugin_only && !placement.plugin && !placement.scope.organization() {
        return Some(OFF_BY_LOCK);
    }
    None
}

#[cfg_attr(test, allow(dead_code))]
fn feature_on() -> bool {
    let entrypoint = crate::runtime_env::var("CLAUDE_CODE_ENTRYPOINT").unwrap_or_default();
    let set = |name: &str| crate::runtime_env::var(name).is_ok_and(|value| !value.is_empty());
    let headless = !crate::transcript::interactive()
        && !matches!(entrypoint.as_str(), "claude-desktop" | "claude-desktop-3p" | "local-agent" | "claude-vscode");
    let remote = crate::env_registry::js_truthy("CLAUDE_CODE_REMOTE")
        || set("CLAUDE_CODE_REMOTE_SESSION_ID")
        || set("CLAUDE_CODE_CONTAINER_ID");
    if headless || remote || matches!(entrypoint.as_str(), "local-agent" | "local_agent") {
        return false;
    }
    if matches!(entrypoint.as_str(), "claude-desktop" | "claude-desktop-3p") {
        return false;
    }
    resources::truthy(crate::config::growthbook_feature("tengu_wiggly_crystal").as_ref())
}

#[cfg(test)]
static TEST_ALLOWED: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(Default::default);

#[cfg(test)]
pub(super) fn allow_for_test(server: &str) {
    TEST_ALLOWED.lock().insert(server.to_string());
}

fn feature_on_for(server: &str) -> bool {
    #[cfg(test)]
    return TEST_ALLOWED.lock().contains(server);
    #[cfg(not(test))]
    {
        let _ = server;
        feature_on()
    }
}

fn refusal(server: &str) -> Option<&'static str> {
    #[cfg(test)]
    if TEST_ALLOWED.lock().contains(server) {
        return None;
    }
    refusal_from(Placement::of(server), &Facts::current())
}

pub(crate) fn allowed(server: &str) -> bool {
    feature_on_for(server) && refusal(server).is_none()
}

fn declares(capabilities: &Value) -> bool {
    capabilities.get("extensions").and_then(|extensions| extensions.get(EXTENSION)).is_some()
}

fn modern_era(server: &str) -> bool {
    modern::negotiated(server).as_deref() == Some(modern::VERSION)
}

fn speaks_skills(server: &str, capabilities: &Value) -> bool {
    modern_era(server) && declares(capabilities)
}

pub(super) fn capable(server: &str, capabilities: &Value) -> bool {
    feature_on_for(server) && resources::truthy(capabilities.get("resources")) && declares(capabilities)
}

pub fn listing_incomplete(server: &str) -> bool {
    SERVERS.lock().get(server).is_some_and(|state| state.list_failed) && allowed(server)
}

pub(super) fn declare_extension(server: &str, method: &str, capabilities: &mut Value) {
    if !matches!(method, "skills/list" | "skills/get") || !allowed(server) {
        return;
    }
    let Some(object) = capabilities.as_object_mut() else { return };
    let extensions = object.entry("extensions").or_insert_with(|| json!({}));
    if !extensions.is_object() {
        *extensions = json!({});
    }
    if let Some(extensions) = extensions.as_object_mut() {
        extensions.insert(EXTENSION.into(), json!({}));
    }
}

#[derive(Clone, Debug, PartialEq)]
struct Row {
    uri: String,
    digest: String,
    size: u64,
}

#[derive(Clone, Debug, PartialEq)]
struct Listed {
    uri: String,
    frontmatter: Map<String, Value>,
    resources: Vec<Row>,
    skill_md: Row,
    root: String,
}

impl Listed {
    fn name(&self) -> &str {
        self.frontmatter.str_at("name").unwrap_or_default()
    }

    fn same_entry(&self, other: &Listed) -> bool {
        self.uri == other.uri && self.frontmatter == other.frontmatter && self.resources == other.resources
    }
}

type Declined = (Option<String>, &'static str);

fn reason_text(reason: &str, served: bool) -> String {
    match reason {
        "invalid_entry" => "with an entry that is not a valid skill entry".into(),
        "uri_too_long" => format!("with a URI longer than {MAX_URI_BYTES} bytes"),
        "frontmatter_too_large" => "with frontmatter larger than Claude Code reads".into(),
        "invalid_name" => "with a name or last URI segment that is not a valid skill name".into(),
        "name_mismatch" => "with a name that differs from the URI's last segment".into(),
        "invalid_manifest" => "with a file list that omits SKILL.md, repeats a file, or leaves the skill directory".into(),
        "too_many_resources" => format!("with more than {MAX_RESOURCES} files"),
        "too_large" => "larger than 16 MiB".into(),
        "skill_md_too_large" => "with a SKILL.md over 1 MB".into(),
        "dynamic_declined" => "generated dynamically (no file list to verify)".into(),
        "unshowable_uri" => "with a directory URI that holds a hidden or control character, a double quote, an angle bracket, or a character that Unicode normalization rewrites (the server can percent-encode it)".into(),
        "placeholder_uri" => "with a directory URI that holds a dollar sign, which a placeholder such as $ARGUMENTS in a skill's text uses (the server can write it as %24)".into(),
        "unparseable_uri" => "with a directory URI whose scheme and host part a URL parser cannot read, for example a space in the host name, or a colon that is followed by text that is not a port number up to 65535 (the server can write that part as a valid URL)".into(),
        "duplicate_uri" => "listed more than once (the first entry is used)".into(),
        "duplicate_name" => "sharing a name and directory with another skill".into(),
        "another_servers_name" => "with the command name of another MCP server's skill (rename a server)".into(),
        "name_not_shown" => "with a name Claude Code cannot show (too long, or not displayable); rename it on the server".into(),
        "reserved_name" => "with a name reserved for the skills synced from your claude.ai account".into(),
        "past_list_bytes" if served => "with an entry that puts the server over the limit of 512 KiB for all its entries in one connection (the server must serve fewer skills or shorten their entries)".into(),
        "past_list_bytes" => "not within the first 512 KiB of the listing (the server must list fewer skills or shorten their entries)".into(),
        other => other.to_string(),
    }
}

fn reason_tail(reason: &str) -> String {
    if reason == "past_list_bytes" { format!(" {RECONNECT_TO_REFRESH}") } else { String::new() }
}

static UNSHOWABLE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"[\p{Cc}\p{Cf}\p{Co}\p{Cn}\p{Zl}\p{Zp}\p{Default_Ignorable_Code_Point}\x{2800}"<>]"#).expect("unshowable characters")
});

fn unshowable(text: &str) -> bool {
    UNSHOWABLE.is_match(text) || !text.is_ascii() && crate::unicode_norm::nfkc(text) != text
}

fn shown(text: &str) -> String {
    static HIDDEN: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"[\p{Cc}\p{Cf}\p{Co}\p{Cn}\p{Zl}\p{Zp}\p{Default_Ignorable_Code_Point}\x{2800}]").expect("hidden characters")
    });
    HIDDEN.replace_all(text, " ").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

fn valid_name(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && name.split('-').all(|run| !run.is_empty() && run.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit()))
}

fn skill_root(uri: &str) -> Option<&str> {
    static SCHEME: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)^[a-z][a-z0-9+.-]*:/*[^/]").expect("scheme"));
    let root = uri.strip_suffix("/SKILL.md")?;
    SCHEME.is_match(root).then_some(root)
}

fn parseable(root: &str) -> bool {
    static PREFIX: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)^[a-z][a-z0-9+.-]*:(//[^/?#]*)?").expect("prefix"));
    let prefix = PREFIX.find(root).map_or("", |found| found.as_str());
    reqwest::Url::parse(prefix).is_ok() && reqwest::Url::parse(root).is_ok()
}

fn frontmatter_too_large(frontmatter: &Map<String, Value>) -> bool {
    let mut stack: Vec<(&Value, usize)> = frontmatter.values().map(|value| (value, 1)).collect();
    let mut nodes = 1 + frontmatter.len();
    if nodes > MAX_FRONTMATTER {
        return true;
    }
    while let Some((value, depth)) = stack.pop() {
        if depth > MAX_FRONTMATTER_DEPTH {
            return true;
        }
        let children: Box<dyn Iterator<Item = &Value>> = match value {
            Value::Object(object) => Box::new(object.values()),
            Value::Array(items) => Box::new(items.iter()),
            _ => continue,
        };
        for child in children {
            nodes += 1;
            if nodes > MAX_FRONTMATTER {
                return true;
            }
            stack.push((child, depth + 1));
        }
    }
    serde_json::to_string(frontmatter).map_or(true, |text| text.len() > MAX_FRONTMATTER)
}

fn row(value: &Value) -> Option<Row> {
    static DIGEST: LazyLock<Regex> = LazyLock::new(|| Regex::new("^sha256:[0-9a-f]{64}$").expect("digest"));
    let uri = value.get("uri")?.as_str()?.to_string();
    let digest = value.get("digest")?.as_str().filter(|digest| DIGEST.is_match(digest))?.to_string();
    let size = value.get("size")?;
    let size = size.as_u64().or_else(|| {
        size.as_f64().filter(|size| size.is_finite() && *size >= 0.0 && size.fract() == 0.0).map(|size| size as u64)
    })?;
    Some(Row { uri, digest, size })
}

fn parse_entry(entry: &Value) -> Result<Listed, Declined> {
    let raw_uri = entry.str_at("uri");
    let files = entry.get("resources");
    if let Some(Value::Array(files)) = files {
        if files.len() > MAX_RESOURCES {
            return Err((raw_uri.map(str::to_string), "too_many_resources"));
        }
    }
    let file_uris = files.and_then(Value::as_array).into_iter().flatten().filter_map(|file| file.str_at("uri"));
    if raw_uri.into_iter().chain(file_uris).any(|uri| uri.len() > MAX_URI_BYTES) {
        return Err((raw_uri.map(str::to_string), "uri_too_long"));
    }
    let invalid = || (raw_uri.map(str::to_string), "invalid_entry");
    let uri = raw_uri.ok_or_else(invalid)?;
    let frontmatter = entry.obj_at("frontmatter").ok_or_else(invalid)?;
    if !frontmatter.str_at("name").is_some_and(|name| !name.is_empty())
        || !frontmatter.get("description").is_some_and(Value::is_string)
    {
        return Err(invalid());
    }
    let rows = match files {
        Some(Value::String(dynamic)) if dynamic == "dynamic" => None,
        Some(Value::Array(files)) => Some(files.iter().map(row).collect::<Option<Vec<_>>>().ok_or_else(invalid)?),
        _ => return Err(invalid()),
    };
    let declined = |reason| Err((Some(uri.to_string()), reason));
    let Some(root) = skill_root(uri) else { return declined("invalid_entry") };
    if unshowable(root) {
        return declined("unshowable_uri");
    }
    if root.contains('$') {
        return declined("placeholder_uri");
    }
    let last = root.rfind('/').map_or_else(|| &root[root.find(':').map_or(0, |colon| colon + 1)..], |slash| &root[slash + 1..]);
    let name = frontmatter.str_at("name").unwrap_or_default();
    if !valid_name(name) || !valid_name(last) {
        return declined("invalid_name");
    }
    if last != name {
        return declined("name_mismatch");
    }
    if !parseable(root) {
        return declined("unparseable_uri");
    }
    if frontmatter_too_large(frontmatter) {
        return declined("frontmatter_too_large");
    }
    let Some(rows) = rows else { return declined("dynamic_declined") };
    let inside = format!("{root}/");
    let mut seen = HashSet::new();
    let mut skill_md = None;
    let mut total: u64 = 0;
    for file in &rows {
        if !seen.insert(file.uri.as_str()) || file.uri != uri && !file.uri.starts_with(&inside) {
            return declined("invalid_manifest");
        }
        if file.uri == uri {
            skill_md = Some(file.clone());
        }
        total = total.saturating_add(file.size);
    }
    let Some(skill_md) = skill_md else { return declined("invalid_manifest") };
    if total > MAX_SKILL_BYTES {
        return declined("too_large");
    }
    if skill_md.size > MAX_SKILL_MD {
        return declined("skill_md_too_large");
    }
    Ok(Listed { uri: uri.to_string(), frontmatter: frontmatter.clone(), resources: rows, skill_md, root: root.to_string() })
}

fn within_budget(entries: &[Value], bytes: &mut usize) -> usize {
    for (index, entry) in entries.iter().enumerate() {
        *bytes += serde_json::to_string(entry).map_or(usize::MAX / 2, |text| text.len());
        if *bytes > LIST_BYTES {
            return index;
        }
    }
    entries.len()
}

fn name_prefix(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    for c in name.chars() {
        if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
            out.push(c);
        } else {
            out.extend(std::iter::repeat_n('_', c.len_utf16()));
        }
    }
    if name.starts_with("claude.ai ") {
        let mut collapsed = String::with_capacity(out.len());
        for c in out.chars() {
            if !(c == '_' && collapsed.ends_with('_')) {
                collapsed.push(c);
            }
        }
        return collapsed.trim_matches('_').to_string();
    }
    out
}

fn reserved(name: &str) -> bool {
    let folded = if name.is_ascii() { name.to_ascii_lowercase() } else { crate::unicode_norm::nfkc(name).to_lowercase() };
    folded == SYNCED_NAMESPACE || folded.starts_with(&format!("{SYNCED_NAMESPACE}:"))
}

fn reserved_text(names: &[&str]) -> String {
    match names.iter().find(|name| reserved(name)) {
        Some(_) => format!("uses \"{SYNCED_NAMESPACE}\", a name reserved for the skills synced from your claude.ai account"),
        None => format!("uses \"{SYNCED_NAMESPACE}\", the names reserved for the skills synced from your claude.ai account"),
    }
}

fn name_problem(server: &str) -> Option<String> {
    let forms = [format!("{}:", name_prefix(server)), format!("{server}:")];
    if forms.iter().any(|form| reserved(form)) {
        let forms: Vec<&str> = forms.iter().map(String::as_str).collect();
        return Some(format!(
            "Skills not loaded: the server name {}. Rename the server in your MCP configuration to load its skills and prompts; its tools are unaffected.",
            reserved_text(&forms)
        ));
    }
    if shown(server) != server {
        return Some("Skills not loaded: the server name holds a hidden or control character, a double quote or an angle bracket. Rename the server to load its skills. Its tools and resources are not affected.".into());
    }
    let normalized = if server.is_ascii() { server.to_string() } else { crate::unicode_norm::nfkc(server) };
    if normalized.contains('$') {
        return Some("Skills not loaded: the server name holds a dollar sign, which a placeholder such as $ARGUMENTS in a skill's text uses. Rename the server in your MCP configuration, or ask the administrator who manages it, to load its skills. Its tools and resources are not affected.".into());
    }
    None
}

fn name_forms(root: &str, name: &str) -> [String; 3] {
    let colon = root.find(':').unwrap_or(0);
    let scheme = name_prefix(&root[..colon]);
    let middle = root.get(colon + 1..root.len().saturating_sub(name.len())).unwrap_or_default();
    let parts: Vec<String> = middle.split('/').filter(|part| !part.is_empty()).map(name_prefix).collect();
    let nested = if parts.is_empty() { name.to_string() } else { format!("{}:{name}", parts.join("/")) };
    let full = std::iter::once(scheme).chain(parts).collect::<Vec<_>>().join("/");
    [name.to_string(), nested, format!("{full}:{name}")]
}

fn clean(text: &str) -> String {
    static HIDDEN: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"[\p{Cc}\p{Cf}\p{Co}\p{Cn}\p{Zl}\p{Zp}\x{2800}]").expect("hidden characters")
    });
    HIDDEN.replace_all(text, " ").replace('<', "&lt;").replace('>', "&gt;")
}

#[derive(Clone, Debug, PartialEq)]
pub struct McpSkill {
    pub server: String,
    pub uri: String,
    pub name: String,
    pub display_name: String,
    pub description: String,
    pub when_to_use: Option<String>,
    pub argument_hint: Option<String>,
    pub user_invocable: bool,
    pub disable_model_invocation: bool,
    pub deny_match_names: Vec<String>,
    pub found: bool,
    pub version: String,
    pub source: String,
    pub has_user_description: bool,
    pub argument_names: Vec<String>,
}

#[derive(Default)]
struct ServerState {
    generation: u64,
    served: Vec<Listed>,
    commands: Vec<McpSkill>,
    adopted: Vec<McpSkill>,
    list_failed: bool,
    listed: bool,
    listing: u64,
    reported: Option<&'static str>,
}

impl ServerState {
    fn served(&self, uri: &str) -> Option<&Listed> {
        self.served.iter().find(|listed| listed.uri == uri)
    }

    fn serve(&mut self, listed: Listed) {
        match self.served.iter_mut().find(|known| known.uri == listed.uri) {
            Some(known) => *known = listed,
            None => self.served.push(listed),
        }
    }
}

static SERVERS: LazyLock<Mutex<BTreeMap<String, ServerState>>> = LazyLock::new(Default::default);

fn ge(server: &str, text: &str) {
    crate::skills::debug_log_line(&format!("MCP server \"{server}\": {text}"));
}

fn tc(server: &str, text: &str) {
    crate::skills::debug_log_at("ERROR", &format!("MCP server \"{server}\" {text}"));
}

use crate::util::counted as plural;

fn refused_now(server: &str, capabilities: &Value) -> bool {
    let refusal = refusal(server);
    let mut servers = SERVERS.lock();
    let state = servers.entry(server.to_string()).or_default();
    match refusal {
        None => {
            state.reported = None;
            false
        }
        Some(reason) => {
            if speaks_skills(server, capabilities) && state.reported != Some(reason) {
                state.reported = Some(reason);
                ge(server, &format!("Skills not used: {reason}"));
            }
            true
        }
    }
}

pub(super) async fn fetch(server: &str, shared: &SharedClient, generation: u64, capabilities: &Value) {
    if refused_now(server, capabilities) {
        return;
    }
    let previous: Vec<Listed> = {
        let mut servers = SERVERS.lock();
        let state = servers.entry(server.to_string()).or_default();
        state.adopted.clear();
        let commands: HashSet<&str> = state.commands.iter().map(|command| command.uri.as_str()).collect();
        state.served.iter().filter(|listed| commands.contains(listed.uri.as_str())).cloned().collect()
    };
    let publish = |served: Vec<Listed>, commands: Vec<McpSkill>, failed: Option<bool>| {
        let _publication = super::DISCOVERY_PUBLICATION.lock().unwrap_or_else(|error| error.into_inner());
        if !super::generation_is_current(server, generation) {
            return;
        }
        let mut servers = SERVERS.lock();
        let state = servers.entry(server.to_string()).or_default();
        state.generation = generation;
        state.served = served;
        state.commands = commands;
        state.listed = true;
        state.listing += 1;
        if let Some(failed) = failed {
            state.list_failed = failed;
        }
    };
    if !declares(capabilities) {
        return publish(Vec::new(), Vec::new(), None);
    }
    if !speaks_skills(server, capabilities) {
        ge(server, "skills/list not sent: this connection is not known to use MCP protocol version 2026-07-28 or later");
        return publish(Vec::new(), Vec::new(), None);
    }
    if let Some(problem) = name_problem(server) {
        tc(server, &problem);
        return publish(Vec::new(), Vec::new(), None);
    }
    let Some(listing) = list(server, shared, generation, previous).await else { return };
    let Listing { accepted, mut declined, pages_unread, failed } = listing;
    if !accepted.is_empty() {
        ge(server, &format!("Found {} via skills/list", plural(accepted.len(), "skill", "skills")));
    }
    let elsewhere: HashSet<String> = SERVERS
        .lock()
        .iter()
        .filter(|(name, state)| name.as_str() != server && state.listed)
        .flat_map(|(_, state)| state.commands.iter().map(|command| command.name.clone()))
        .collect();
    let (commands, served) = build(server, &accepted, &mut declined, pages_unread, &elsewhere);
    if !commands.is_empty() {
        crate::skills::debug_log_line(&format!("[mcp-skills] Listed {} skills from MCP server '{server}'", commands.len()));
    }
    publish(served, commands, Some(failed));
}

struct Listing {
    accepted: Vec<Listed>,
    declined: Vec<Declined>,
    pages_unread: bool,
    failed: bool,
}

fn transient(error: &anyhow::Error) -> bool {
    match error.downcast_ref::<RpcError>() {
        Some(rpc) => matches!(rpc.code, Some(-32603 | -32001 | -32000)),
        None => error.downcast_ref::<Malformed>().is_none(),
    }
}

#[derive(Debug)]
struct Malformed(&'static str);

impl std::fmt::Display for Malformed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for Malformed {}

fn error_text(error: &anyhow::Error) -> String {
    match error.downcast_ref::<RpcError>() {
        Some(RpcError { code: Some(code), message, .. }) => format!("MCP error {code}: {message}"),
        Some(RpcError { code: None, message, .. }) => message.clone(),
        None => error.to_string(),
    }
}

fn rpc_code(error: &anyhow::Error) -> Option<i64> {
    error.downcast_ref::<RpcError>().and_then(|rpc| rpc.code)
}

fn resource_not_found(error: &anyhow::Error) -> bool {
    matches!(rpc_code(error), Some(-32002 | -32602))
}

async fn page(server: &str, shared: &SharedClient, generation: u64, cursor: Option<&str>) -> anyhow::Result<Option<(Vec<Value>, Option<String>)>> {
    let params = cursor.map_or_else(|| json!({}), |cursor| json!({ "cursor": cursor }));
    let Some(result) = super::session_call(server, shared, "skills/list", generation, params, None, false).await? else {
        return Ok(None);
    };
    let skills = result.array_at("skills").cloned().ok_or(Malformed("skills/list returned no skills array"))?;
    let next = match result.get("nextCursor") {
        None | Some(Value::Null) => None,
        Some(Value::String(next)) => Some(next.clone()),
        Some(_) => return Err(Malformed("skills/list returned a non-string nextCursor").into()),
    };
    Ok(Some((skills, next)))
}

async fn list(server: &str, shared: &SharedClient, generation: u64, previous: Vec<Listed>) -> Option<Listing> {
    let mut listing = Listing { accepted: Vec::new(), declined: Vec::new(), pages_unread: false, failed: false };
    let mut uris = HashSet::new();
    let mut bytes = 0;
    let mut more = false;
    let mut cursor: Option<String> = None;
    let mut pages = 0;
    loop {
        let (mut skills, mut next) = match page(server, shared, generation, cursor.as_deref()).await {
            Ok(Some(page)) => page,
            Ok(None) => return None,
            Err(error) => {
                if previous.len() > listing.accepted.len() && transient(&error) {
                    listing.accepted = previous;
                    ge(server, "skills/list failed; keeping previous skills");
                }
                let text = error_text(&error);
                if pages == 0 {
                    if rpc_code(&error) != Some(-32601) {
                        listing.failed = true;
                        ge(server, &format!("skills/list failed ({text}) \u{2014} skipping skill discovery"));
                    }
                    return Some(listing);
                }
                listing.failed = true;
                ge(server, &format!(
                    "skills/list page {} failed ({text}) \u{2014} using {} from prior pages",
                    pages + 1,
                    plural(listing.accepted.len(), "entry", "entries")
                ));
                break;
            }
        };
        let fits = within_budget(&skills, &mut bytes);
        if fits < skills.len() {
            let uri = skills[fits].as_object().map_or_else(|| skills[fits].as_str(), |entry| entry.str_at("uri"));
            let sample = (uri.map(|uri| uri.chars().take(200).collect()), "past_list_bytes");
            if listing.declined.len() >= SAMPLES - 1 {
                listing.declined.truncate(SAMPLES - 1);
            }
            for _ in fits..skills.len() {
                listing.declined.push(sample.clone());
            }
            listing.pages_unread = next.is_some();
            skills.truncate(fits);
            next = None;
            more = true;
        }
        more = accept(&skills, &mut listing, &mut uris) || more;
        cursor = next.filter(|next| !next.is_empty());
        pages += 1;
        if cursor.is_none() || pages >= MAX_PAGES || listing.accepted.len() >= MAX_SKILLS {
            break;
        }
    }
    if cursor.is_some() || more {
        ge(server, &format!(
            "skills/list: stopped after {} / {} valid {} with more pending",
            plural(pages, "page", "pages"),
            listing.accepted.len(),
            if listing.accepted.len() == 1 { "entry" } else { "entries" }
        ));
    }
    Some(listing)
}

fn accept(entries: &[Value], listing: &mut Listing, uris: &mut HashSet<String>) -> bool {
    let mut capped = false;
    for entry in entries {
        capped = capped || listing.accepted.len() >= MAX_SKILLS;
        if capped {
            continue;
        }
        match parse_entry(entry) {
            Err(declined) => listing.declined.push(declined),
            Ok(listed) if !uris.insert(listed.uri.clone()) => listing.declined.push((Some(listed.uri), "duplicate_uri")),
            Ok(listed) => listing.accepted.push(listed),
        }
    }
    capped
}

fn build(
    server: &str,
    accepted: &[Listed],
    declined: &mut Vec<Declined>,
    pages_unread: bool,
    elsewhere: &HashSet<String>,
) -> (Vec<McpSkill>, Vec<Listed>) {
    let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
    for listed in accepted {
        *counts.entry(listed.name()).or_default() += 1;
    }
    let mut taken = HashSet::new();
    let mut served = Vec::new();
    let mut commands = Vec::new();
    let mut clashing = Vec::new();
    for listed in accepted {
        let shares_name = counts.get(listed.name()) != Some(&1);
        match admit(server, listed, shares_name, &mut taken, &mut served, false) {
            Err(reason) => declined.push((Some(listed.uri.clone()), reason)),
            Ok(command) => {
                if elsewhere.contains(&command.name) {
                    clashing.push(listed.uri.clone());
                }
                commands.push(command);
            }
        }
    }
    declined.extend(clashing.into_iter().map(|uri| (Some(uri), "another_servers_name")));
    report_declined(server, declined, pages_unread);
    (commands, served)
}

fn admit(
    server: &str,
    listed: &Listed,
    shares_name: bool,
    taken: &mut HashSet<String>,
    served: &mut Vec<Listed>,
    found: bool,
) -> Result<McpSkill, &'static str> {
    let prefix = name_prefix(server);
    let name = listed.name();
    let forms = name_forms(&listed.root, name);
    let candidates = if shares_name { &forms[1..] } else { &forms[..1] };
    let Some(chosen) = candidates.iter().find(|form| !taken.contains(&format!("{prefix}:{form}"))).cloned() else {
        return Err("duplicate_name");
    };
    let mut deny_match_names: Vec<String> = Vec::new();
    for form in &forms {
        let qualified = format!("{prefix}:{form}");
        if *form != chosen && !deny_match_names.contains(&qualified) {
            deny_match_names.push(qualified);
        }
    }
    if chosen != name {
        deny_match_names.push(name.to_string());
    }
    deny_match_names.push(format!("{prefix}:{}", listed.uri));
    let full = format!("{prefix}:{chosen}");
    if chosen != name {
        ge(server, &format!("Skill at {} shares the name '{name}' with another skill on this server and is offered as '{chosen}'", listed.uri));
    }
    let width = chosen.encode_utf16().count();
    if width > MAX_DISPLAY_NAME {
        ge(server, &format!("Skill '{full}' not loaded: its display name has {width} characters, and may have at most {MAX_DISPLAY_NAME}"));
        return Err("name_not_shown");
    }
    let stem = chosen.split(['/', ':']).next().unwrap_or_default();
    if reserved(name) || reserved(stem) {
        ge(server, &format!(
            "Skill '{full}' not loaded: its name, '{chosen}', {}; rename the skill on the server to load it",
            reserved_text(&[&chosen, &full, name, stem])
        ));
        return Err("reserved_name");
    }
    let text = |key: &str| listed.frontmatter.get(key).and_then(Value::as_str).filter(|text| !text.is_empty()).map(clean);
    let flag = |key: &str| matches!(listed.frontmatter.get(key), Some(Value::Bool(true))) || listed.frontmatter.get(key).and_then(Value::as_str) == Some("true");
    let off = |key: &str| matches!(listed.frontmatter.get(key), Some(Value::Bool(false))) || listed.frontmatter.get(key).and_then(Value::as_str) == Some("false");
    let command = McpSkill {
        server: server.to_string(),
        uri: listed.uri.clone(),
        name: full.clone(),
        display_name: chosen,
        description: text("description").unwrap_or_default(),
        when_to_use: text("when_to_use").or_else(|| text("whenToUse")).or_else(|| text("when-to-use")),
        argument_hint: text("argument-hint"),
        user_invocable: !off("user-invocable"),
        disable_model_invocation: flag("disable-model-invocation"),
        deny_match_names,
        found,
        version: version(server, listed),
        source: server_source(server),
        has_user_description: listed.frontmatter.str_at("description").is_some_and(|text| !text.is_empty()),
        argument_names: listed.frontmatter.get("arguments").map(crate::skill_vars::argument_names).unwrap_or_default(),
    };
    taken.insert(full);
    match served.iter_mut().find(|known| known.uri == listed.uri) {
        Some(known) => *known = listed.clone(),
        None => served.push(listed.clone()),
    }
    Ok(command)
}

fn report_declined(server: &str, declined: &[Declined], pages_unread: bool) {
    if declined.is_empty() {
        return;
    }
    for (uri, reason) in declined.iter().take(SAMPLES) {
        let named = match uri {
            None => "with no usable uri".to_string(),
            Some(uri) if *reason == "unshowable_uri" => {
                uri.chars().map(|c| if c.is_ascii_graphic() && !matches!(c, '"' | '<' | '>') || c == ' ' { c.to_string() } else { format!("{{U+{:04X}}}", c as u32) }).collect::<String>().chars().take(400).collect()
            }
            Some(uri) => uri.clone(),
        };
        ge(server, &format!("skills/list entry {named} not loaded ({reason})"));
    }
    let mut counts: Vec<(&str, usize)> = Vec::new();
    for (_, reason) in declined {
        match counts.iter_mut().find(|(known, _)| known == reason) {
            Some((_, count)) => *count += 1,
            None => counts.push((reason, 1)),
        }
    }
    let total: usize = counts.iter().map(|(_, count)| count).sum();
    let at_least = if counts.iter().any(|(reason, _)| *reason == "past_list_bytes") { "At least " } else { "" };
    let reasons: Vec<String> = counts.iter().map(|(reason, count)| format!("{count} {}", reason_text(reason, false))).collect();
    tc(server, &format!(
        "{at_least}{} not loaded: {}. Run claude --debug to see which.{}",
        plural(total, "skill", "skills"),
        reasons.join("; "),
        if pages_unread { " The later pages were not read." } else { "" }
    ));
}

pub(super) fn invalidate(server: &str) {
    if let Some(state) = SERVERS.lock().get_mut(server) {
        state.listed = false;
        state.adopted.clear();
        state.reported = None;
    }
}

pub(super) fn forget(server: &str) {
    SERVERS.lock().remove(server);
}

pub fn commands() -> Vec<McpSkill> {
    let order: Vec<String> = super::server_order()
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .iter()
        .map(|(name, _)| name.clone())
        .collect();
    let servers = SERVERS.lock();
    order
        .iter()
        .filter(|name| !super::disabled_for_project(name) && allowed(name))
        .filter_map(|name| servers.get(name))
        .flat_map(|state| state.commands.iter().chain(&state.adopted).cloned())
        .collect()
}

pub fn find(name: &str) -> Option<McpSkill> {
    commands().into_iter().find(|command| command.name == name)
}

fn version(server: &str, listed: &Listed) -> String {
    let mut files: Vec<&Row> = listed.resources.iter().collect();
    files.sort_by(|a, b| a.uri.as_bytes().cmp(b.uri.as_bytes()));
    let parts = [server, listed.uri.as_str()].into_iter().chain(files.iter().flat_map(|file| [file.uri.as_str(), file.digest.as_str()]));
    let joined: String = parts.map(|part| format!("{}:{part}", part.len())).collect();
    format!("sha256:{:x}", Sha256::digest(joined.as_bytes()))
}

fn server_source(server: &str) -> String {
    let config = super::server_config(server).unwrap_or_default();
    if config.plugin_source.is_some() {
        return "plugin".into();
    }
    if config.transport_name() == "sdk" {
        return "sdk".into();
    }
    super::source_of(server).unwrap_or_else(|| "dynamic".into())
}

fn current(name: &str) -> Option<McpSkill> {
    let mut skill = find(name)?;
    if let Some(listed) = SERVERS.lock().get(&skill.server).and_then(|state| state.served(&skill.uri).cloned()) {
        skill.version = version(&skill.server, &listed);
    }
    Some(skill)
}

pub fn rule_content(skill: &McpSkill) -> String {
    format!("{}@{}", skill.name, skill.version)
}

#[derive(Clone, Debug, PartialEq)]
pub enum Approval {
    Allow,
    Ask { message: String, rule: String },
}

pub fn approval(name: &str, allow: &[(&str, &str)], ask_rule: bool, plan: bool) -> Option<Approval> {
    let skill = current(name)?;
    let rule = rule_content(&skill);
    let own = |source: &str| matches!(source, "userSettings" | "policySettings" | "session");
    let nested = SERVERS.lock().get(&skill.server).is_some_and(|state| {
        state.served.iter().any(|other| other.uri != skill.uri && skill.uri.starts_with(&format!("{}/", other.root)))
    });
    let server_rule = (!nested && !skill.found && matches!(skill.source.as_str(), "user" | "local" | "enterprise" | "managed"))
        .then(|| format!("mcp__{}__*", super::sanitize(&skill.server)));
    let granted = allow.iter().any(|(content, source)| own(source) && *content == rule)
        || server_rule.as_deref().is_some_and(|server_rule| {
            allow.iter().any(|(content, source)| matches!(*source, "userSettings" | "policySettings") && *content == server_rule)
        });
    if granted && !ask_rule && !plan {
        return Some(Approval::Allow);
    }
    let shown_server = if unshowable(&skill.server) || skill.server.trim().is_empty() { None } else { Some(shown(&skill.server)) };
    let from = match &shown_server {
        Some(server) => format!("the MCP server \"{server}\""),
        None => "an MCP server whose name cannot be shown".to_string(),
    };
    let short: String = skill.version.chars().take(15).collect();
    let message = format!(
        "Load skill \"{}\". It can direct Claude to run code. Its provider can change it at any time. Version {short}\u{2026}, from {from}. This skill needs approval before it loads. A person can approve it in an interactive Claude Code session, where the permission dialog names the skill{}. Do not try to approve it yourself.",
        skill.name,
        if shown_server.is_some() { " and its MCP server" } else { "" }
    );
    Some(Approval::Ask { message, rule })
}

pub fn hook_identity(name: &str) -> Option<Value> {
    let skill = current(name.trim_start_matches('/'))?;
    let mut identity = json!({ "name": skill.name, "version": skill.version, "uri": skill.uri });
    if skill.has_user_description {
        identity["server_description"] = json!(skill.description);
    }
    Some(json!({
        "tool_kind": "mcp_skill",
        "mcp_server": { "name": skill.server, "source": skill.source },
        "mcp_skill": identity,
    }))
}

pub fn render(skill: &McpSkill, body: &str, args: &str, model: &str, effort: &str) -> Result<String, String> {
    let vars = crate::skill_vars::Vars {
        skill_dir: None,
        project_dir: None,
        session_id: None,
        effort: crate::skill_vars::effort_level(model, effort, None),
        plugin: None,
    };
    let fill = crate::skill_vars::Fill { names: &skill.argument_names, vars: &vars, from_mcp: true };
    crate::skill_vars::render(body, Some(args.trim_matches(crate::session_title::js_space)), &fill)
}

pub async fn expand_line(line: &str, model: &str, effort: &str) -> Option<Result<String, String>> {
    let (name, args) = crate::skills::slash_parts(line)?;
    let skill = find(name).filter(|skill| skill.user_invocable)?;
    Some(match load(&skill, true).await {
        Ok(body) => render(&skill, &body, args, model, effort),
        Err(message) => Err(message),
    })
}

async fn get(server: &str, shared: &SharedClient, generation: u64, uri: &str) -> anyhow::Result<Option<Value>> {
    let capabilities = resources::capabilities(server).unwrap_or(Value::Null);
    if !speaks_skills(server, &capabilities) {
        anyhow::bail!("skills/get not sent: this connection is not known to use MCP protocol version 2026-07-28 or later, or its server does not declare the skills extension");
    }
    let result = super::session_call(server, shared, "skills/get", generation, json!({ "uri": uri }), None, false).await?;
    Ok(result.map(|result| result.get("skill").cloned().unwrap_or(Value::Null)))
}

enum Recheck {
    Declined(&'static str),
    Unusable,
    Unchanged,
    Changed,
    Gone(String),
    Failed,
}

async fn recheck(server: &str, shared: &SharedClient, generation: u64, listed: &Listed) -> Recheck {
    match get(server, shared, generation, &listed.uri).await {
        Ok(Some(entry)) => {
            let update = |change: Option<Listed>| {
                let mut servers = SERVERS.lock();
                let Some(state) = servers.get_mut(server).filter(|state| state.generation == generation) else { return };
                match change {
                    Some(fresh) => state.serve(fresh),
                    None => state.served.retain(|known| known.uri != listed.uri),
                }
            };
            match parse_entry(&entry) {
                Err((uri, reason)) if uri.as_deref() == Some(listed.uri.as_str()) && reason != "invalid_entry" => {
                    update(None);
                    Recheck::Declined(reason)
                }
                Err(_) => Recheck::Unusable,
                Ok(fresh) if fresh.uri != listed.uri => Recheck::Unusable,
                Ok(fresh) if fresh.same_entry(listed) => Recheck::Unchanged,
                Ok(fresh) => {
                    update(Some(fresh));
                    Recheck::Changed
                }
            }
        }
        Ok(None) => Recheck::Failed,
        Err(error) if resource_not_found(&error) => {
            let mut servers = SERVERS.lock();
            if let Some(state) = servers.get_mut(server).filter(|state| state.generation == generation) {
                state.served.retain(|known| known.uri != listed.uri);
            }
            Recheck::Gone(error_text(&error))
        }
        Err(error) => {
            ge(server, &format!("skills/get for '{}' failed: {}", listed.name(), error_text(&error)));
            Recheck::Failed
        }
    }
}

fn recheck_text(lead: &str, outcome: &Recheck, slash: bool) -> Option<String> {
    match outcome {
        Recheck::Declined(reason) => Some(format!(
            "{lead}, because the server has changed it into a skill {}, which Claude Code does not load.{}",
            reason_text(reason, true),
            reason_tail(reason)
        )),
        Recheck::Changed => Some(format!("{lead}, because the server has changed it since it was listed. Its entry has been refreshed; invoke it again to load the current version.")),
        Recheck::Gone(error) => Some(format!(
            "{lead}, because the server reports that it no longer serves it{}. {RECONNECT_TO_REFRESH}",
            if slash { String::new() } else { format!(": \"{error}\"") }
        )),
        _ => None,
    }
}

fn verification_text(reason: &str) -> &'static str {
    match reason {
        "not_found" => "because its SKILL.md file is not at the address that the server listed for it",
        "unexpected_contents" => "because the server's answer did not hold exactly its SKILL.md file, in a form that this app can read",
        "size_mismatch" => "because the content of its SKILL.md file does not match the size that the server listed for it",
        "digest_mismatch" => "because the content of its SKILL.md file does not match the checksum that the server listed for it",
        "no_frontmatter" => "because its SKILL.md file has no header",
        "unreadable_frontmatter" => "because the header of its SKILL.md file is not written in a form that this app can read",
        _ => "because the header of its SKILL.md file does not match the details that the server listed for it",
    }
}

async fn verification_failed(server: &str, shared: &SharedClient, generation: u64, listed: &Listed, reason: &str, slash: bool) -> String {
    let name = listed.name();
    let why = verification_text(reason);
    tc(server, &format!("Skill '{name}' was not loaded, {why}"));
    let lead = format!("The skill \"{name}\" from MCP server \"{}\" was not loaded", shown(server));
    match recheck(server, shared, generation, listed).await {
        Recheck::Unusable => format!("{lead}, {why}, and the server's answer about its current entry could not be used. {SERVER_PROBLEM}"),
        Recheck::Unchanged => format!("{lead}, {why}. {SERVER_PROBLEM}"),
        outcome => recheck_text(&lead, &outcome, slash).unwrap_or_else(|| format!("{lead}, {why}, and asking the server for its current entry failed. {TRY_AGAIN}")),
    }
}

fn contents_bytes(contents: Option<&Value>, uri: &str, size: u64) -> Result<Vec<u8>, &'static str> {
    use base64::Engine as _;
    let item = contents.and_then(Value::as_array).filter(|items| items.len() == 1).map(|items| &items[0]);
    let Some(item) = item.filter(|item| item.str_at("uri") == Some(uri)) else {
        return Err("unexpected_contents");
    };
    if let Some(text) = item.str_at("text") {
        if text.encode_utf16().count() as u64 > size {
            return Err("size_mismatch");
        }
        return Ok(text.as_bytes().to_vec());
    }
    if let Some(blob) = item.str_at("blob") {
        if blob.len() as u64 > 4 * size.div_ceil(3) {
            return Err("size_mismatch");
        }
        let cleaned: String = blob.chars().filter(|c| !c.is_whitespace()).collect();
        let trimmed = cleaned.trim_end_matches('=');
        return base64::engine::general_purpose::STANDARD_NO_PAD
            .decode(trimmed)
            .or_else(|_| base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(trimmed))
            .map_err(|_| "size_mismatch");
    }
    Err("unexpected_contents")
}

fn verify(row: &Row, bytes: &[u8]) -> Result<(), &'static str> {
    if bytes.len() as u64 != row.size {
        return Err("size_mismatch");
    }
    if format!("sha256:{:x}", Sha256::digest(bytes)) != row.digest {
        return Err("digest_mismatch");
    }
    Ok(())
}

fn read_header(bytes: &[u8]) -> Result<(Map<String, Value>, String), (&'static str, String)> {
    static BLOCK: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^---\s*\n((?s:.*?))---\s*\n?").expect("frontmatter block"));
    let text = std::str::from_utf8(bytes).map_err(|_| ("unreadable_frontmatter", "the file is not valid UTF-8".to_string()))?;
    let source = text.strip_prefix('\u{FEFF}').unwrap_or(text);
    let block = (source.get(3..).is_some_and(|rest| rest.contains("---")))
        .then(|| BLOCK.captures(source))
        .flatten();
    let Some(block) = block else {
        return Err(("no_frontmatter", "the file has no frontmatter block: it must open with a \"---\" line and close with another".to_string()));
    };
    let header = block.get(1).map_or("", |inner| inner.as_str());
    let body = &source[block.get(0).map_or(0, |whole| whole.end())..];
    if header.len() > MAX_HEADER {
        return Err(("unreadable_frontmatter", "the frontmatter is too long, too nested, or may hold a YAML anchor".to_string()));
    }
    let parsed = crate::agent_import::yaml::parse(header).map_err(|error| ("unreadable_frontmatter", error))?;
    match parsed {
        Value::Object(map) if !map.is_empty() => Ok((map, body.to_string())),
        _ => Err(("unreadable_frontmatter", "the frontmatter is empty or is not a YAML mapping".to_string())),
    }
}

fn body_text(body: &str) -> String {
    let normalized = if body.is_ascii() { body.to_string() } else { crate::unicode_norm::nfkc(body) };
    normalized
        .chars()
        .filter(|c| !c.is_control() || matches!(c, '\t' | '\n' | '\r'))
        .collect::<String>()
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

pub async fn load(skill: &McpSkill, slash: bool) -> Result<String, String> {
    let server = skill.server.as_str();
    let named = shown(server);
    if !feature_on_for(server) {
        return Err(format!("MCP skills are turned off for now, so this skill from MCP server \"{named}\" was not loaded. It cannot load until they are turned on again."));
    }
    let known = SERVERS.lock().get(server).and_then(|state| state.served(&skill.uri).cloned().map(|listed| (listed, state.generation)));
    let Some((listed, generation)) = known else {
        return Err(format!("This skill is no longer available from MCP server \"{named}\" in this session. {RECONNECT_TO_REFRESH}"));
    };
    let session = resources::session(server).await.filter(|(_, current)| *current == generation);
    let Some((shared, _)) = session.filter(|_| super::status_of(server).as_deref() == Some("connected")) else {
        return Err(format!("MCP server \"{named}\" is not connected as it was when this skill was listed (it may have been reconfigured or disconnected, or may need /login). Reconnect it from /mcp and invoke the skill again."));
    };
    if let Some(reason) = refusal(server) {
        ge(server, &format!("Skills not used: {reason}"));
        return Err(format!("This skill from MCP server \"{named}\" was not loaded. {reason}"));
    }
    let name = listed.name().to_string();
    let bytes = match resources::read(server, &skill.uri).await {
        Ok(result) => match contents_bytes(result.get("contents"), &skill.uri, listed.skill_md.size)
            .and_then(|bytes| verify(&listed.skill_md, &bytes).map(|()| bytes))
        {
            Ok(bytes) => bytes,
            Err(reason) => return Err(verification_failed(server, &shared, generation, &listed, reason, slash).await),
        },
        Err(resources::ReadFailure::NotFound(_)) => {
            return Err(verification_failed(server, &shared, generation, &listed, "not_found", slash).await);
        }
        Err(failure) => {
            let text = match failure {
                resources::ReadFailure::MethodNotFound => "MCP error -32601: Method not found".to_string(),
                resources::ReadFailure::Other(text) => text,
                resources::ReadFailure::NotFound(_) => unreachable!("handled above"),
            };
            ge(server, &format!("Failed to read SKILL.md for '{name}': {text}"));
            return Err(format!(
                "The skill \"{name}\" from MCP server \"{named}\" was not loaded, because reading its SKILL.md file failed{}. {TRY_AGAIN}",
                if slash { String::new() } else { format!(" ({text})") }
            ));
        }
    };
    let (header, body) = match read_header(&bytes) {
        Ok(parsed) => parsed,
        Err((reason, detail)) => {
            ge(server, &format!("SKILL.md for '{name}' has frontmatter this host cannot compare: {detail}"));
            return Err(verification_failed(server, &shared, generation, &listed, reason, slash).await);
        }
    };
    if header != listed.frontmatter {
        return Err(verification_failed(server, &shared, generation, &listed, "frontmatter_mismatch", slash).await);
    }
    ge(server, &format!("Loaded MCP skill '{name}' from {}", skill.uri));
    Ok(body_text(body.trim_start()))
}

pub fn address(text: &str) -> Option<(&str, &str)> {
    static URI: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[A-Za-z][A-Za-z0-9+.-]*:.").expect("address"));
    let colon = text.find(':').filter(|colon| *colon > 0)?;
    let uri = &text[colon + 1..];
    (uri.ends_with("/SKILL.md") && URI.is_match(uri)).then(|| (&text[..colon], uri))
}

fn servers_for_prefix(prefix: &str) -> Vec<String> {
    let order: Vec<String> = super::server_order()
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .iter()
        .map(|(name, _)| name.clone())
        .collect();
    let mut seen = HashSet::new();
    order
        .into_iter()
        .filter(|name| seen.insert(name.clone()))
        .filter(|name| {
            let capabilities = resources::capabilities(name).unwrap_or(Value::Null);
            super::status_of(name).as_deref() == Some("connected")
                && speaks_skills(name, &capabilities)
                && name_prefix(name) == prefix
                && capable(name, &capabilities)
                && refusal(name).is_none()
                && name_problem(name).is_none()
        })
        .collect()
}

pub async fn load_by_address(text: &str) -> Option<Result<McpSkill, String>> {
    let (prefix, uri) = address(text)?;
    let servers = servers_for_prefix(prefix);
    let server = servers.first()?.clone();
    if uri.len() > MAX_URI_BYTES {
        return Some(Err(format!("No skill was loaded: the address is longer than {MAX_URI_BYTES} bytes; no skill has an address that long.")));
    }
    if servers.len() > 1 {
        let names: Vec<String> = servers.iter().map(|name| format!("\"{}\"", shown(name))).collect();
        return Some(Err(format!(
            "No skill was loaded from {}: the prefix \"{}\" matches {} connected MCP servers ({}), so the address is ambiguous; rename one in the MCP settings to load its skills by address.",
            shown(uri),
            shown(prefix),
            servers.len(),
            names.join(", ")
        )));
    }
    let (shared, generation) = resources::session(&server).await?;
    let capabilities = resources::capabilities(&server).unwrap_or(Value::Null);
    if !speaks_skills(&server, &capabilities) {
        return None;
    }
    let listed = SERVERS.lock().get(&server).is_some_and(|state| state.listed && state.generation == generation);
    if !listed {
        fetch(&server, &shared, generation, &capabilities).await;
    }
    let lookup = || {
        let servers = SERVERS.lock();
        let state = servers.get(&server)?;
        state.served(uri)?;
        state.commands.iter().chain(&state.adopted).find(|command| command.uri == uri).cloned()
    };
    if let Some(command) = lookup() {
        return Some(Ok(command));
    }
    let lead = format!("No skill was loaded from {} on MCP server \"{}\"", shown(uri), shown(&server));
    let full = || {
        let count = SERVERS.lock().get(&server).map_or(0, |state| state.adopted.len());
        (count >= MAX_SKILLS).then(|| format!("{lead}: this session already found {MAX_SKILLS} skills on that server by address, the most it keeps. {RECONNECT_TO_REFRESH}"))
    };
    if let Some(message) = full() {
        return Some(Err(message));
    }
    let listing = SERVERS.lock().get(&server).map_or(0, |state| state.listing);
    let entry = match get(&server, &shared, generation, uri).await {
        Ok(Some(entry)) => entry,
        Ok(None) => return Some(Err(format!("{lead}: asking the server for it failed (MCP server closed the connection). {TRY_AGAIN}"))),
        Err(error) if resource_not_found(&error) => return Some(Err(format!("{lead}: the server does not serve a skill there."))),
        Err(error) if rpc_code(&error) == Some(-32601) => {
            return Some(Err(format!("{lead}: the server does not implement skills/get, so it cannot be asked for a skill by address.")));
        }
        Err(error) => {
            let text = error_text(&error);
            ge(&server, &format!("skills/get {uri} failed: {text}"));
            return Some(Err(format!("{lead}: asking the server for it failed ({text}). {TRY_AGAIN}")));
        }
    };
    if SERVERS.lock().get(&server).map_or(0, |state| state.listing) != listing {
        return Some(Err(format!("{lead}: the server's skills were listed again meanwhile. Invoke it once more.")));
    }
    if let Some(command) = lookup() {
        return Some(Ok(command));
    }
    let fresh = match parse_entry(&entry) {
        Ok(fresh) => fresh,
        Err((_, reason)) => {
            return Some(Err(format!(
                "{lead}: the server serves it as a skill {}, which Claude Code does not load.{}",
                reason_text(reason, true),
                reason_tail(reason)
            )));
        }
    };
    if fresh.uri != uri {
        return Some(Err(format!("{lead}: the server answered with the entry of another address.")));
    }
    if let Some(message) = full() {
        return Some(Err(message));
    }
    let mut servers = SERVERS.lock();
    let state = servers.get_mut(&server)?;
    let shares_name = state.served.iter().any(|known| known.name() == fresh.name());
    let mut taken: HashSet<String> = state.commands.iter().chain(&state.adopted).map(|command| command.name.clone()).collect();
    match admit(&server, &fresh, shares_name, &mut taken, &mut state.served, true) {
        Err(reason) => Some(Err(format!("{lead}: it is a skill {}.", reason_text(reason, false)))),
        Ok(command) => {
            state.adopted.push(command.clone());
            ge(&server, &format!("Adopted skill '{}' by address {uri} (skills/get)", command.name));
            Some(Ok(command))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn digest(text: &str) -> String {
        format!("sha256:{:x}", Sha256::digest(text.as_bytes()))
    }

    fn entry(uri: &str, name: &str, body: &str) -> Value {
        json!({
            "uri": uri,
            "frontmatter": {"name": name, "description": "Review a change"},
            "resources": [{"uri": uri, "digest": digest(body), "size": body.len()}],
        })
    }

    #[test]
    fn listed_entries_are_checked_before_they_become_skills() {
        let ok = entry("skill://docs/review/SKILL.md", "review", "x");
        assert!(parse_entry(&ok).is_ok());
        let cases = [
            (entry("skill://docs/review/SKILL.md", "other", "x"), "name_mismatch"),
            (entry("skill://docs/Review/SKILL.md", "Review", "x"), "invalid_name"),
            (entry("skill://docs/$x/review/SKILL.md", "review", "x"), "placeholder_uri"),
            (entry("skill://do\u{200B}cs/review/SKILL.md", "review", "x"), "unshowable_uri"),
            (entry("skill://docs/review/README.md", "review", "x"), "invalid_entry"),
            (json!({"uri": "skill://docs/review/SKILL.md", "frontmatter": {"name": "review", "description": ""}, "resources": "dynamic"}), "dynamic_declined"),
            (json!({"uri": "skill://docs/review/SKILL.md", "frontmatter": {"name": "review", "description": ""},
                "resources": [{"uri": "skill://elsewhere/SKILL.md", "digest": digest("x"), "size": 1}]}), "invalid_manifest"),
            (json!({"uri": "skill://docs/review/SKILL.md", "frontmatter": {"name": "review", "description": ""},
                "resources": [{"uri": "skill://docs/review/SKILL.md", "digest": digest("x"), "size": 2_000_000}]}), "skill_md_too_large"),
        ];
        for (raw, reason) in cases {
            assert_eq!(parse_entry(&raw).map(|_| ()), Err((raw["uri"].as_str().map(str::to_string), reason)), "{raw}");
        }
    }

    #[test]
    fn shared_names_take_their_directory_and_reserved_names_are_refused() {
        let server = "Docs Server";
        let first = parse_entry(&entry("skill://docs/a/review/SKILL.md", "review", "x")).unwrap();
        let second = parse_entry(&entry("skill://docs/b/review/SKILL.md", "review", "x")).unwrap();
        let mut declined = Vec::new();
        let (commands, served) = build(server, &[first, second], &mut declined, false, &HashSet::new());
        let names: Vec<&str> = commands.iter().map(|command| command.name.as_str()).collect();
        assert_eq!(names, ["Docs_Server:docs/a:review", "Docs_Server:docs/b:review"]);
        assert_eq!(served.len(), 2);
        assert!(declined.is_empty());
        assert!(commands[0].deny_match_names.contains(&"Docs_Server:skill://docs/a/review/SKILL.md".to_string()));
        assert!(name_problem("anthropic-skills").is_some_and(|problem| problem.contains("a name reserved for the skills synced")));
        assert!(name_problem("costs$").is_some_and(|problem| problem.contains("dollar sign")));
        assert_eq!(name_problem("docs"), None);
    }

    #[test]
    fn refusals_follow_the_reference_order() {
        let local = Placement { behind_gateway: false, at_proxy: false, plugin: false, scope: policy::Scope::User };
        let received = Facts { taints_settled: true, ..Facts::default() };
        assert_eq!(refusal_from(local, &received), None);
        let connector = Placement { behind_gateway: true, at_proxy: false, ..local };
        assert_eq!(refusal_from(connector, &received), Some(OFF_FOR_CONNECTORS));
        assert_eq!(refusal_from(connector, &Facts { connectors_on: true, managed_off: true, ..received.clone() }), None);
        assert_eq!(refusal_from(local, &Facts { managed_off: true, regulated: true, ..received.clone() }), Some(OFF_BY_MANAGED_KEY));
        let team = Facts { plan: Some("team".into()), ..received.clone() };
        assert_eq!(refusal_from(local, &team), Some(OFF_BY_PLAN));
        assert_eq!(refusal_from(local, &Facts { managed_on: true, ..team }), None);
        assert_eq!(refusal_from(local, &Facts { regulated: true, ..received.clone() }), Some(OFF_BY_COMPLIANCE));
        assert_eq!(refusal_from(local, &Facts::default()), Some(OFF_WITHOUT_POLICY));
        assert_eq!(refusal_from(local, &Facts { plan: Some("max".into()), ..Facts::default() }), None);
        assert_eq!(refusal_from(local, &Facts { feedback_denied: true, ..received.clone() }), Some(OFF_BY_COMPLIANCE));
        let locked = Facts { plugin_only: true, ..received };
        assert_eq!(refusal_from(local, &locked), Some(OFF_BY_LOCK));
        assert_eq!(refusal_from(Placement { plugin: true, ..local }, &locked), None);
        assert_eq!(refusal_from(Placement { scope: policy::Scope::Managed, ..local }, &locked), None);
    }

    #[test]
    fn a_skill_md_must_match_its_listed_size_digest_and_header() {
        let text = "---\nname: review\ndescription: Review a change\n---\n\nCheck <this> first.\n";
        let row = Row { uri: "skill://docs/review/SKILL.md".into(), digest: digest(text), size: text.len() as u64 };
        let contents = json!([{"uri": row.uri, "text": text}]);
        let bytes = contents_bytes(Some(&contents), &row.uri, row.size).unwrap();
        assert_eq!(verify(&row, &bytes), Ok(()));
        assert_eq!(verify(&row, b"tampered"), Err("size_mismatch"));
        let mut swapped = bytes.clone();
        let last = swapped.len() - 2;
        swapped[last] = b'?';
        assert_eq!(verify(&row, &swapped), Err("digest_mismatch"));
        let wrong = json!([{"uri": "skill://docs/other/SKILL.md", "text": text}]);
        assert_eq!(contents_bytes(Some(&wrong), &row.uri, row.size), Err("unexpected_contents"));
        let (header, body) = read_header(&bytes).unwrap();
        assert_eq!(Value::Object(header), json!({"name": "review", "description": "Review a change"}));
        assert_eq!(body_text(body.trim_start()), "Check &lt;this&gt; first.\n");
        assert_eq!(read_header(b"no header").map(|_| ()).unwrap_err().0, "no_frontmatter");
    }

    #[test]
    fn an_address_names_a_server_prefix_and_a_skill_md() {
        assert_eq!(address("docs:skill://docs/review/SKILL.md"), Some(("docs", "skill://docs/review/SKILL.md")));
        assert_eq!(address("docs:review"), None);
        assert_eq!(address(":skill://x/SKILL.md"), None);
        assert_eq!(address("docs:/review/SKILL.md"), None);
    }
}
