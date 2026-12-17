use serde_json::Value;

use crate::mcp::ServerConfig;

const ADVICE_GATE: &str = "tengu_fluttering_rose";

pub(crate) const ORGANIZATION_CONNECTS: [&str; 3] = ["id_jag_with_auto_connect", "auto_connect", "auth_allows_auto_connect"];

pub(crate) fn claude_ai_origin() -> String {
    crate::runtime_env::var("CLAUDE_AI_ORIGIN").ok().filter(|origin| !origin.is_empty()).unwrap_or_else(|| "https://claude.ai".to_string())
}

pub(crate) fn connectors_page() -> String {
    format!("{}/customize/connectors", claude_ai_origin())
}

fn link_id(id: &str) -> String {
    match id.strip_prefix("mcprs") {
        Some(rest) => format!("mcpsrv{rest}"),
        None => id.to_string(),
    }
}

fn component(value: &str) -> String {
    let mut out = String::new();
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&byte) {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

pub(crate) fn start_auth_url(config: &ServerConfig) -> Option<String> {
    let org = crate::oauth::load().and_then(|stored| stored.organization_uuid).filter(|org| !org.is_empty())?;
    let id = config.extra.get("id").and_then(Value::as_str).filter(|id| !id.is_empty())?;
    let surface = crate::runtime_env::var("CLAUDE_CODE_ENTRYPOINT").ok().filter(|entry| !entry.is_empty()).unwrap_or_else(|| "cli".into());
    Some(format!("{}/api/organizations/{org}/mcp/start-auth/{}?product_surface={}", claude_ai_origin(), link_id(id), component(&surface)))
}

fn query(pairs: &[(&str, &str)]) -> String {
    let mut url = reqwest::Url::parse("http://x/").expect("static url");
    url.query_pairs_mut().extend_pairs(pairs.iter().copied());
    url.query().unwrap_or("").to_string()
}

pub(crate) fn needed_url(needed: &str) -> String {
    format!("{}?{}", connectors_page(), query(&[("needed", needed), ("return", "terminal")]))
}

pub(crate) fn custom_connector_url(name: &str, url: &str) -> String {
    format!("{}?{}", connectors_page(), query(&[("modal", "add-custom-connector"), ("connectorName", name), ("connectorUrl", url)]))
}

pub(crate) fn plan() -> Option<String> {
    crate::oauth::load().and_then(|stored| stored.subscription_type)
}

fn session() -> crate::startup_fetch::Session {
    let api_key = crate::runtime_env::var("ANTHROPIC_API_KEY").ok().filter(|key| !key.is_empty());
    let token = crate::runtime_env::var("ANTHROPIC_AUTH_TOKEN").is_ok_and(|token| !token.is_empty());
    crate::startup_fetch::Session { print: true, claude_ai: crate::oauth::load().is_some() && api_key.is_none() && !token, api_key }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum ListFailure {
    Unavailable,
    Unreachable,
}

pub(crate) async fn list() -> Result<Vec<(String, ServerConfig)>, ListFailure> {
    let session = session();
    crate::startup_fetch::note_list_eligibility(&session);
    if crate::startup_fetch::connectors_disabled(&session).is_some() {
        return Err(ListFailure::Unavailable);
    }
    let scoped = crate::oauth::load().is_some_and(|stored| stored.scopes.iter().any(|scope| scope == "user:mcp_servers"));
    if !scoped {
        return Err(ListFailure::Unavailable);
    }
    crate::startup_fetch::try_claude_ai_connectors(&session).await.ok_or(ListFailure::Unreachable)
}

pub(crate) fn address_key(url: &str) -> Option<String> {
    let mut parsed = reqwest::Url::parse(url).ok()?;
    let _ = parsed.set_username("");
    let _ = parsed.set_password(None);
    parsed.set_fragment(None);
    let path = parsed.path().trim_end_matches('/').to_string();
    parsed.set_path(if path.is_empty() { "/" } else { &path });
    let text = parsed.to_string();
    Some(if parsed.query().is_some() { text } else { text.trim_end_matches('/').to_string() })
}

#[derive(Default)]
pub(crate) struct AtAddress {
    pub listed: bool,
    pub organization_blocks_all: bool,
    pub connectors: Vec<(String, ServerConfig)>,
}

impl AtAddress {
    pub(crate) fn names(&self) -> Vec<String> {
        self.connectors.iter().map(|(name, _)| name.clone()).collect()
    }

    pub(crate) fn reason(config: &ServerConfig) -> Option<&str> {
        config.extra.get("ineligibleReason").and_then(Value::as_str)
    }

    pub(crate) fn any_reason(&self, wanted: &[&str]) -> bool {
        self.connectors.iter().any(|(_, config)| Self::reason(config).is_some_and(|reason| wanted.contains(&reason)))
    }
}

fn organization_blocked(config: &ServerConfig) -> bool {
    config.extra.get("enterpriseManaged").and_then(Value::as_bool) == Some(true) && config.extra.get("eligible").and_then(Value::as_bool) == Some(false)
}

fn disabled_here(name: &str) -> bool {
    let cwd = std::env::current_dir().unwrap_or_default();
    crate::config::read_global_root()
        .get("projects")
        .and_then(|projects| projects.get(crate::config::project_config_key(&cwd)))
        .and_then(|project| project.get("disabledMcpServers"))
        .and_then(Value::as_array)
        .is_some_and(|names| names.iter().any(|entry| entry.as_str() == Some(name)))
}

pub(crate) fn at_address(connectors: &[(String, ServerConfig)], url: &str) -> AtAddress {
    let Some(key) = address_key(url) else { return AtAddress::default() };
    let here: Vec<&(String, ServerConfig)> = connectors.iter().filter(|(_, config)| config.url.as_deref().and_then(address_key).as_deref() == Some(key.as_str())).collect();
    let policy = crate::mcp::policy::Policy::current();
    let usable = here
        .iter()
        .filter(|(name, config)| !policy.blocks(name, config, crate::mcp::policy::Scope::ClaudeAi, false) && !disabled_here(name) && !organization_blocked(config))
        .map(|entry| (*entry).clone())
        .collect();
    AtAddress {
        listed: !here.is_empty(),
        organization_blocks_all: !here.is_empty() && here.iter().all(|(_, config)| organization_blocked(config)),
        connectors: usable,
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Fixer {
    You,
    PluginAuthor,
    Administrator,
    Configurer,
}

impl Fixer {
    fn label(self) -> &'static str {
        match self {
            Fixer::You => "You",
            Fixer::PluginAuthor => "The plugin's author",
            Fixer::Administrator => "Your admin",
            Fixer::Configurer => "Whoever configured this server",
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Advice {
    Connected { connector_names: Vec<String> },
    Connect { connector_names: Vec<String>, url: String },
    OrganizationConnects,
    AskAdmin,
    RegisterApp(Fixer),
    FollowServiceSetup(Fixer),
}

pub(crate) fn advice_text(advice: &Advice) -> String {
    match advice {
        Advice::Connected { .. } => "This service doesn't accept sign-ins from Claude Code. It's already connected through your Claude account, and its tools load as a claude.ai connector. If they're missing, restart Claude Code.".into(),
        Advice::Connect { .. } => "This service doesn't accept sign-ins from Claude Code. Connect it on claude.ai to use it here.".into(),
        Advice::OrganizationConnects => "This service doesn't accept sign-ins from Claude Code. Your organization connects it for you on claude.ai. If its tools are missing, ask your admin.".into(),
        Advice::AskAdmin => "This service doesn't accept sign-ins from Claude Code. No claude.ai connector for it is available to you. Your admin can add one or give you access.".into(),
        Advice::RegisterApp(fixer) => {
            if crate::env_registry::env_bool("CLAUDE_CODE_REMOTE") {
                let entry = if *fixer != Fixer::PluginAuthor {
                    ", get this server's own entry removed (while that entry exists, a connector at the same address may not load in new sessions)"
                } else {
                    ""
                };
                format!(
                    "Claude Code couldn't register with this service. Claude Code can't suggest another way to sign in unless claude.ai offers it as a connector: Connect it there{entry}, then start a new session.\nConnectors are at {}",
                    connectors_page()
                )
            } else if *fixer == Fixer::You {
                "This service doesn't accept sign-ins from Claude Code. To fix that, register an app with the service (redirect URL http://localhost:<port>/callback), then remove this server and add it again with the same options plus --client-id <id>, --callback-port <port> and, if the service issues a secret, --client-secret.".into()
            } else {
                format!("This service doesn't accept sign-ins from Claude Code. {} can fix that by registering an app with the service.", fixer.label())
            }
        }
        Advice::FollowServiceSetup(fixer) => {
            let who = if *fixer == Fixer::You { "Update".to_string() } else { format!("{} can update", fixer.label()) };
            format!("This service no longer lets Claude Code register to sign in at this address (HTTP 410 Gone). {who} this server's entry by following the service's current setup instructions.")
        }
    }
}

fn registration_status(message: &str) -> Option<u16> {
    let after = message.split("Dynamic Client Registration rejected (HTTP ").nth(1)?;
    after.get(..3)?.parse().ok()
}

fn registration_refused(message: &str, discovered: bool) -> bool {
    let Some(cause) = message.strip_prefix("SDK auth failed: ") else { return false };
    if cause.contains("Incompatible auth server: does not support dynamic client registration") {
        return true;
    }
    if !discovered {
        return false;
    }
    match registration_status(cause) {
        Some(status) => (400..500).contains(&status) && status != 408 && status != 429,
        None => ["invalid_client_metadata", "invalid_client", "unauthorized_client"].iter().any(|code| cause.contains(code)),
    }
}

pub(crate) async fn registration_advice(message: &str, name: &str, config: &ServerConfig, scope: Option<&str>) -> Option<Advice> {
    if crate::config::growthbook_feature(ADVICE_GATE) != Some(Value::Bool(true)) {
        return None;
    }
    if !matches!(config.transport_name().as_str(), "http" | "sse") {
        return None;
    }
    let discovered = crate::mcp_oauth::metadata_found(name, config);
    if !registration_refused(message, discovered) {
        return None;
    }
    let fixer = match scope {
        Some("local" | "user" | "project") => Fixer::You,
        Some("enterprise" | "managed") => Fixer::Administrator,
        _ if config.extra.get("pluginSource").is_some_and(|source| !source.is_null()) => Fixer::PluginAuthor,
        _ => Fixer::Configurer,
    };
    if message.strip_prefix("SDK auth failed: ").and_then(registration_status) == Some(410) {
        return Some(Advice::FollowServiceSetup(fixer));
    }
    let listed = list().await;
    let url = config.url.as_deref().unwrap_or("");
    let found = listed.as_ref().map(|list| at_address(list, url)).unwrap_or_default();
    if found.any_reason(&["connected"]) {
        return Some(Advice::Connected { connector_names: found.names() });
    }
    if found.any_reason(&ORGANIZATION_CONNECTS) {
        return Some(Advice::OrganizationConnects);
    }
    if let Some((_, first)) = found.connectors.first() {
        let single = found.connectors.len() == 1 && AtAddress::reason(first).is_some();
        let link = single.then(|| start_auth_url(first)).flatten().unwrap_or_else(connectors_page);
        return Some(Advice::Connect { connector_names: found.names(), url: link });
    }
    if !found.listed && listed.is_ok() && crate::startup_fetch::is_official_mcp_url(url) {
        match plan().as_deref() {
            Some("pro" | "max") => return Some(Advice::Connect { connector_names: found.names(), url: connectors_page() }),
            Some("team" | "enterprise") => return Some(Advice::AskAdmin),
            _ => {}
        }
    }
    Some(Advice::RegisterApp(fixer))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registration_refusals_follow_the_status() {
        let refused = "SDK auth failed: Dynamic Client Registration rejected (HTTP 403): {}";
        assert!(registration_refused(refused, true));
        assert!(!registration_refused(refused, false));
        assert!(!registration_refused("SDK auth failed: Dynamic Client Registration rejected (HTTP 429): {}", true));
        assert!(registration_refused("SDK auth failed: Incompatible auth server: does not support dynamic client registration", false));
        assert_eq!(registration_status("Dynamic Client Registration rejected (HTTP 410): gone"), Some(410));
    }

    #[test]
    fn gone_registration_advice_names_who_updates() {
        assert_eq!(
            advice_text(&Advice::FollowServiceSetup(Fixer::PluginAuthor)),
            "This service no longer lets Claude Code register to sign in at this address (HTTP 410 Gone). The plugin's author can update this server's entry by following the service's current setup instructions."
        );
        assert!(advice_text(&Advice::FollowServiceSetup(Fixer::You)).ends_with("(HTTP 410 Gone). Update this server's entry by following the service's current setup instructions."));
    }

    #[test]
    fn start_links_use_the_directory_spelling() {
        assert_eq!(link_id("mcprs_abc"), "mcpsrv_abc");
        assert!(custom_connector_url("My Server", "https://e.example/mcp").contains("modal=add-custom-connector&connectorName=My+Server&connectorUrl=https%3A%2F%2Fe.example%2Fmcp"));
    }
}
