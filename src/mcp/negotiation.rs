use std::sync::LazyLock;
use std::time::Duration;

use serde_json::Value;

use super::ServerConfig;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Negotiation {
    Legacy,
    Auto { probe: Duration },
}

const AUTO_TRANSPORTS: [&str; 4] = ["http", "claudeai-proxy", "ccr-proxy", "stdio"];
const PROBE_TIMEOUT_MS: u64 = 5000;
const STDIO_PROBE_TIMEOUT_MS: u64 = 3000;

fn toolport_path(path: &str) -> bool {
    let Some(rest) = path.strip_prefix("/internal/v2/ccr-sessions/") else { return false };
    let Some(id) = rest.strip_suffix("/toolport/mcp") else { return false };
    !id.is_empty() && id.bytes().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
}

pub(crate) fn transport_kind(server: &str, config: &ServerConfig) -> &'static str {
    let url = config.url.as_deref();
    match config.transport_name().as_str() {
        "stdio" if crate::chrome::runs_in_process(server) => "in-process",
        "http" | "streamable-http" => {
            let on_ingress = url.is_some_and(super::policy::on_ingress);
            if on_ingress && url.and_then(|url| reqwest::Url::parse(url).ok()).is_some_and(|url| toolport_path(url.path())) {
                "ccr-toolport"
            } else if on_ingress {
                "ccr-proxy"
            } else {
                "http"
            }
        }
        "sse" => "sse",
        "ws" => "ws",
        "sse-ide" | "ws-ide" => "ide",
        "claudeai-proxy" => "claudeai-proxy",
        "sdk" => "sdk-control",
        _ => "stdio",
    }
}

fn env_choice() -> Option<&'static str> {
    let raw = crate::env_registry::env_str("MCP_PROTOCOL_NEGOTIATION")?;
    match raw.as_str() {
        "legacy" => Some("legacy"),
        "auto" => Some("auto"),
        _ => {
            crate::skills::debug_log_at("WARN", &format!("MCP_PROTOCOL_NEGOTIATION={raw} is invalid; expected 'legacy' or 'auto' \u{2014} ignoring"));
            None
        }
    }
}

fn flag_off(name: &str) -> bool {
    crate::config::growthbook_feature(name) == Some(Value::Bool(false))
}

fn upstream_host(url: &str) -> Option<String> {
    if !super::policy::on_ingress(url) {
        return None;
    }
    let parsed = reqwest::Url::parse(url).ok()?;
    let upstream = parsed.query_pairs().find(|(key, _)| key == "mcp_url").map(|(_, value)| value.into_owned())?;
    if upstream.is_empty() {
        return None;
    }
    let upstream = reqwest::Url::parse(&upstream).ok()?;
    matches!(upstream.scheme(), "http" | "https" | "ws" | "wss").then(|| upstream.host_str().unwrap_or_default().to_lowercase())
}

pub(crate) fn denylisted(config: &ServerConfig) -> bool {
    super::schema_norm::gate("tengu_mcp_negotiation_server_denylist", Some(config), false)
}

pub(crate) fn decide(kind: &str, config: Option<&ServerConfig>, denylisted_now: Option<bool>) -> Negotiation {
    let choice = env_choice();
    if choice == Some("legacy") || v1_compat() {
        return Negotiation::Legacy;
    }
    let third = super::connection_timeout_ms() / 3;
    let remote = Negotiation::Auto { probe: Duration::from_millis(PROBE_TIMEOUT_MS.min(third)) };
    let stdio = Negotiation::Auto { probe: Duration::from_millis(STDIO_PROBE_TIMEOUT_MS.min(third)) };
    if choice == Some("auto") {
        if !AUTO_TRANSPORTS.contains(&kind) {
            return Negotiation::Legacy;
        }
        return if kind == "stdio" { stdio } else { remote };
    }
    let decided = match kind {
        "http" if flag_off("tengu_mcp_protocol_negotiation_http") => Negotiation::Legacy,
        "claudeai-proxy" if flag_off("tengu_mcp_protocol_negotiation_claudeai") => Negotiation::Legacy,
        "stdio" if flag_off("tengu_mcp_protocol_negotiation_stdio") => Negotiation::Legacy,
        "ccr-proxy" if flag_off("tengu_mcp_protocol_negotiation_ccr") => Negotiation::Legacy,
        "http" | "claudeai-proxy" | "ccr-proxy" => remote,
        "stdio" => stdio,
        _ => Negotiation::Legacy,
    };
    let Some(config) = config else { return decided };
    if decided == Negotiation::Legacy || !denylisted_now.unwrap_or_else(|| denylisted(config)) {
        return decided;
    }
    let matched = match config.url.as_deref() {
        None => "a url-less server (the '*' entry)".to_string(),
        Some(url) => {
            let host = reqwest::Url::parse(url)
                .map(|parsed| parsed.host_str().unwrap_or_default().to_string())
                .unwrap_or_else(|_| "a server with an unparseable url".to_string());
            match upstream_host(url) {
                Some(upstream) => format!("the proxy host {host} or the mcp_url host {upstream}"),
                None => host,
            }
        }
    };
    crate::skills::debug_log_line(&format!("MCP era negotiation denylist matched {matched}; the legacy handshake applies"));
    Negotiation::Legacy
}

static V1_SELECTED: LazyLock<bool> = LazyLock::new(|| {
    let raw = crate::env_registry::env_str("MCP_SDK_GENERATION");
    let chosen = match raw.as_deref() {
        Some(value @ ("v1" | "v2")) => Some(value),
        Some(other) => {
            crate::skills::debug_log_at("WARN", &format!("MCP_SDK_GENERATION={other} is invalid; expected 'v1' or 'v2' \u{2014} ignoring"));
            None
        }
        None => None,
    };
    let source = match chosen {
        None => "default",
        Some("v2") => "env",
        Some(_) => "env_v1_compat",
    };
    let v1 = chosen == Some("v1");
    if v1 {
        crate::skills::debug_log_at(
            "WARN",
            "The v1 MCP client was selected, but this build has only the v2 client. It uses the older handshake and relaxed sign-in checks.",
        );
    }
    crate::skills::debug_log_line(&format!("mcp runtime arm: v2 (source: {source})"));
    v1
});

pub(crate) fn v1_compat() -> bool {
    *V1_SELECTED
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn toolport_path_needs_the_exact_route() {
        assert!(toolport_path("/internal/v2/ccr-sessions/cse_abc-1/toolport/mcp"));
        assert!(!toolport_path("/internal/v2/ccr-sessions//toolport/mcp"));
        assert!(!toolport_path("/internal/v2/ccr-sessions/a/b/toolport/mcp"));
        assert!(!toolport_path("/v2/ccr-sessions/abc/toolport/mcp"));
        assert!(!toolport_path("/internal/v2/ccr-sessions/abc/toolport/mcp/"));
    }

    #[test]
    fn kinds_without_a_probe_open_legacy() {
        for kind in ["sse", "ws", "ide", "ccr-toolport", "in-process", "sdk-control"] {
            assert_eq!(decide(kind, None, None), Negotiation::Legacy, "{kind}");
        }
    }

    #[test]
    fn stdio_probes_for_at_most_three_seconds() {
        match decide("stdio", None, None) {
            Negotiation::Auto { probe } => assert!(probe <= Duration::from_millis(STDIO_PROBE_TIMEOUT_MS)),
            Negotiation::Legacy => {}
        }
    }

    #[test]
    fn an_install_without_served_flags_uses_the_v2_client_and_negotiates() {
        assert!(!v1_compat());
        for kind in ["http", "claudeai-proxy", "stdio", "ccr-proxy"] {
            assert!(matches!(decide(kind, None, None), Negotiation::Auto { .. }), "{kind}");
        }
    }
}
