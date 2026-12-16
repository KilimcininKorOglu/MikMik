use std::collections::{HashMap, HashSet};

use serde_json::{json, Value};

pub(crate) const SOURCE: &str = "mcp_step_up_reauth";
pub(crate) const HEADER: &str = "MCP";
pub(crate) const GATE: &str = "tengu_mcp_step_up_auth_dialog";
pub(crate) const CHOICE_REAUTHENTICATE: &str = "Re-authenticate in browser";
pub(crate) const CHOICE_NOT_NOW: &str = "Not now";
pub(crate) const REAUTHENTICATE_DESCRIPTION: &str = "Signs this server out until you finish authorizing in the browser (for the scope above plus what it already has); if you do not finish, run /mcp to sign back in. The tool call is retried once afterwards";
pub(crate) const NOT_NOW_DESCRIPTION: &str = "The tool call fails with the permission error; other tools keep working";

const SCOPE_DISPLAY_LIMIT: usize = 200;

const UNPRINTABLE: [char; 18] = [
    '<', '>', '"', ';', '\u{2018}', '\u{2019}', '\u{201A}', '\u{201C}', '\u{201D}', '\u{201E}',
    '\u{00AB}', '\u{00BB}', '\u{2039}', '\u{203A}', '\u{2329}', '\u{232A}', '\u{27E8}', '\u{27E9}',
];

pub(crate) fn display_scope(raw: &str) -> Option<String> {
    if raw.chars().any(|c| c.is_control()) || raw.chars().count() > SCOPE_DISPLAY_LIMIT {
        return None;
    }
    if raw.chars().any(|c| UNPRINTABLE.contains(&c)) {
        return None;
    }
    if collapse(raw) != raw || raw.is_empty() {
        return None;
    }
    Some(raw.to_string())
}

pub(crate) fn shown_scope(raw: &str) -> String {
    let clean: String = raw
        .chars()
        .map(|c| if c.is_control() || UNPRINTABLE.contains(&c) { ' ' } else { c })
        .collect();
    let collapsed = collapse(&clean);
    if collapsed.chars().count() > SCOPE_DISPLAY_LIMIT {
        format!("{}\u{2026}", collapsed.chars().take(SCOPE_DISPLAY_LIMIT).collect::<String>())
    } else {
        collapsed
    }
}

fn collapse(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

pub(crate) fn normalized_scope(raw: &str) -> String {
    let mut tokens: Vec<&str> = raw.split(' ').filter(|token| !token.is_empty()).collect();
    tokens.sort_unstable();
    tokens.join(" ")
}

pub(crate) fn covers(configured: &str, requested: &str) -> bool {
    let have: HashSet<&str> = configured.split(' ').filter(|token| !token.is_empty()).collect();
    requested.split(' ').filter(|token| !token.is_empty()).all(|token| have.contains(token))
}

pub(crate) fn permitted(configured_scopes: Option<&str>, metadata_url: Option<&str>, requested: &str) -> bool {
    if configured_scopes.is_none() && metadata_url.is_none() {
        return true;
    }
    let Some(configured) = configured_scopes else { return false };
    if requested.is_empty() {
        return false;
    }
    covers(configured, requested)
}

pub(crate) fn failure_text(server: &str, scope: &str) -> String {
    if super::is_reply_server(server) {
        return super::REPLY_SERVER_ACCESS_LOST.to_string();
    }
    format!(
        "MCP server \"{server}\" needs additional permissions (scope: \"{}\") \u{2014} run /mcp to re-authenticate",
        shown_scope(scope)
    )
}

pub(crate) fn question(server: &str, scope: &str) -> String {
    format!(
        "MCP server \"{server}\" needs additional permissions for this tool (it asked for the scope \"{scope}\"). Re-authenticate now?"
    )
}

pub(crate) fn enabled() -> bool {
    crate::config::growthbook_gate(GATE)
}

pub(crate) fn choices() -> [(&'static str, &'static str); 2] {
    [
        (CHOICE_REAUTHENTICATE, REAUTHENTICATE_DESCRIPTION),
        (CHOICE_NOT_NOW, NOT_NOW_DESCRIPTION),
    ]
}

pub(crate) fn payload(server: &str, scope: &str) -> Value {
    json!({
        "questions": [{
            "question": question(server, scope),
            "header": HEADER,
            "options": choices()
                .iter()
                .map(|(label, description)| json!({"label": label, "description": description}))
                .collect::<Vec<_>>(),
            "multiSelect": false,
        }],
        "metadata": { "source": SOURCE },
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Decision {
    Reauthenticate,
    Declined,
}

pub(crate) fn decision(answer: &str) -> Decision {
    if answer.trim() == CHOICE_REAUTHENTICATE {
        Decision::Reauthenticate
    } else {
        Decision::Declined
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Reason {
    ScopeNotDisplayable,
    RechallengedAfterReauth,
}

impl Reason {
    pub(crate) fn code(self) -> &'static str {
        match self {
            Reason::ScopeNotDisplayable => "scope_not_displayable",
            Reason::RechallengedAfterReauth => "rechallenged_after_reauth",
        }
    }
}

static EXHAUSTED: std::sync::LazyLock<parking_lot::Mutex<HashMap<String, HashSet<String>>>> =
    std::sync::LazyLock::new(Default::default);

pub(crate) fn exhausted(server_key: &str, scope: &str) -> bool {
    EXHAUSTED
        .lock()
        .get(server_key)
        .is_some_and(|sets| sets.contains(&normalized_scope(scope)))
}

pub(crate) fn note_rechallenge(server_key: &str, previous: &str, current: &str) -> Option<Reason> {
    let previous = normalized_scope(previous);
    let current = normalized_scope(current);
    if current != previous {
        return None;
    }
    let mut exhausted = EXHAUSTED.lock();
    let sets = exhausted.entry(server_key.to_string()).or_default();
    if !sets.insert(previous) {
        return None;
    }
    Some(Reason::RechallengedAfterReauth)
}

pub(crate) fn clear_exhausted(server_key: &str) {
    EXHAUSTED.lock().remove(server_key);
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Challenge {
    pub error: Option<String>,
    pub scope: Option<String>,
    pub resource_metadata: Option<String>,
    pub error_description: Option<String>,
}

pub(crate) fn challenge(header: Option<&str>) -> Challenge {
    let Some(header) = header else { return Challenge::default() };
    let Some((scheme, rest)) = header.split_once(' ') else { return Challenge::default() };
    if !scheme.eq_ignore_ascii_case("bearer") || rest.trim().is_empty() {
        return Challenge::default();
    }
    Challenge {
        error: parameter(rest, "error"),
        scope: parameter(rest, "scope"),
        resource_metadata: parameter(rest, "resource_metadata"),
        error_description: parameter(rest, "error_description"),
    }
}

fn parameter(header: &str, name: &str) -> Option<String> {
    let rest = parameter_after(header, name)?;
    let rest = rest.trim_start();
    if let Some(quoted) = rest.strip_prefix('"') {
        let end = quoted.find('"')?;
        let value = &quoted[..end];
        return (!value.is_empty()).then(|| value.to_string());
    }
    let end = rest.find([',', ' ']).unwrap_or(rest.len());
    let value = &rest[..end];
    (!value.is_empty()).then(|| value.to_string())
}

fn parameter_after<'a>(header: &'a str, name: &str) -> Option<&'a str> {
    let mut from = 0;
    while let Some(at) = header[from..].find(name) {
        let at = from + at;
        let boundary = header[..at].chars().next_back().is_none_or(|c| c == ',' || c == ' ');
        let after = &header[at + name.len()..];
        if boundary {
            if let Some(value) = after.strip_prefix('=') {
                return Some(value);
            }
        }
        from = at + name.len();
        if from >= header.len() {
            break;
        }
    }
    None
}

static CHALLENGED: std::sync::LazyLock<parking_lot::Mutex<HashMap<String, (String, String)>>> =
    std::sync::LazyLock::new(Default::default);

pub(crate) fn note_challenged(tool_use_id: &str, server: &str, scope: &str) {
    CHALLENGED.lock().insert(tool_use_id.to_string(), (server.to_string(), scope.to_string()));
}

pub(crate) fn take_challenged(tool_use_id: &str) -> Option<(String, String)> {
    CHALLENGED.lock().remove(tool_use_id)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Flow {
    Reauthenticated,
    Declined,
    Failed,
}

pub(crate) fn offered(server: &str, config: &crate::mcp::ServerConfig, scope: &str) -> bool {
    let configured = crate::mcp_oauth::configured_scopes(config);
    let metadata = crate::mcp_oauth::configured_metadata_url(config);
    permitted(configured.as_deref(), metadata.as_deref(), scope)
        && !exhausted(&crate::mcp_oauth::server_key(server, config), scope)
}

pub(crate) fn reauthenticated_content(content: Value, server: &str, scope: &str) -> Value {
    let lead = format!("Re-authenticated MCP server \"{server}\" (scope: \"{}\")", shown_scope(scope));
    match content {
        Value::String(text) => Value::String(format!("{lead}\n\n{text}")),
        Value::Array(mut blocks) => {
            blocks.insert(0, json!({ "type": "text", "text": lead }));
            Value::Array(blocks)
        }
        Value::Null => json!([{ "type": "text", "text": lead }]),
        other => other,
    }
}

type Flight = futures_util::future::Shared<futures_util::future::BoxFuture<'static, Flow>>;

static FLIGHTS: std::sync::LazyLock<parking_lot::Mutex<HashMap<String, Flight>>> = std::sync::LazyLock::new(Default::default);

pub(crate) async fn reauthenticate(
    tx: &tokio::sync::mpsc::UnboundedSender<crate::agent::AgentEvent>,
    server: &str,
    config: &crate::mcp::ServerConfig,
    scope: &str,
) -> Flow {
    use futures_util::FutureExt;
    let key = crate::mcp_oauth::server_key(server, config);
    let flight = {
        let mut flights = FLIGHTS.lock();
        if let Some(flight) = flights.get(&key) {
            flight.clone()
        } else {
            let (tx, server, config, scope, done_key) = (tx.clone(), server.to_string(), config.clone(), scope.to_string(), key.clone());
            let flight: Flight = async move {
                let flow = run(&tx, &server, &config, &scope).await;
                FLIGHTS.lock().remove(&done_key);
                flow
            }
            .boxed()
            .shared();
            flights.insert(key, flight.clone());
            flight
        }
    };
    flight.await
}

async fn run(
    tx: &tokio::sync::mpsc::UnboundedSender<crate::agent::AgentEvent>,
    server: &str,
    config: &crate::mcp::ServerConfig,
    scope: &str,
) -> Flow {
    let log = |text: String| crate::skills::debug_log_line(&format!("MCP server \"{server}\": {text}"));
    let key = crate::mcp_oauth::server_key(server, config);
    let still_here = || crate::mcp::server_config(server).is_some_and(|now| crate::mcp_oauth::server_key(server, &now) == key);
    let Some(shown) = display_scope(scope) else {
        return Flow::Declined;
    };
    let (reply, answered) = tokio::sync::oneshot::channel();
    let asked = tx.send(crate::agent::AgentEvent::PermissionRequest {
        tool: "AskUserQuestion".into(),
        input: payload(server, &shown),
        reason: None,
        streak: None,
        auto_deny: None,
        no_always_allow: true,
        requested_by: None,
        reply,
    });
    if asked.is_err() {
        return Flow::Declined;
    }
    let question = question(server, &shown);
    let chose = match answered.await {
        Ok(crate::agent::PermissionResponse::Allow { input: Some(input), .. }) => input
            .get("answers")
            .and_then(|answers| answers.get(&question))
            .and_then(Value::as_str)
            .is_some_and(|label| decision(label) == Decision::Reauthenticate),
        _ => false,
    };
    if !chose {
        return Flow::Declined;
    }
    if !still_here() {
        return Flow::Failed;
    }
    let notices = tx.clone();
    let named = server.to_string();
    let hooks = crate::mcp_oauth::FlowHooks {
        on_authorization_url: std::sync::Arc::new(move |url: String| {
            crate::skills::debug_log_line(&format!("MCP server \"{named}\": Step-up re-auth authorization URL: {url}"));
            let lead = format!("Opening your browser to re-authenticate MCP server \"{named}\".");
            let text = if url.chars().any(char::is_control) {
                format!("{lead} If it doesn't open, run /mcp to sign back in; its sign-in screen shows the link.")
            } else {
                format!("{lead} If it doesn't open, use this link to the server's sign-in page: {url}")
            };
            let _ = notices.send(crate::agent::AgentEvent::RawSystem(json!({
                "type": "system",
                "subtype": "informational",
                "content": text,
                "isMeta": false,
                "level": "suggestion",
            })));
        }),
        skip_browser_open: false,
    };
    let cancel = std::sync::Arc::new(tokio::sync::Notify::new());
    if let Err(error) = crate::mcp_oauth::perform_flow(server, config, hooks, cancel, None).await {
        log(format!("Step-up re-auth flow failed: {error}"));
        return Flow::Failed;
    }
    if !still_here() {
        return Flow::Failed;
    }
    if let Err(error) = crate::mcp::reconnect_server(server).await {
        log(format!("Step-up re-auth reconnect failed: {error}"));
        return Flow::Failed;
    }
    if !still_here() || crate::mcp::status_of(server).as_deref() != Some("connected") {
        return Flow::Failed;
    }
    Flow::Reauthenticated
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_bearer_challenge_yields_its_parameters() {
        let parsed = challenge(Some(
            "Bearer resource_metadata=\"https://m.example/.well-known/oauth-protected-resource\", error=\"insufficient_scope\", error_description=\"more needed\", scope=\"files:write admin\"",
        ));
        assert_eq!(parsed.error.as_deref(), Some("insufficient_scope"));
        assert_eq!(parsed.scope.as_deref(), Some("files:write admin"));
        assert_eq!(parsed.error_description.as_deref(), Some("more needed"));
        assert_eq!(parsed.resource_metadata.as_deref(), Some("https://m.example/.well-known/oauth-protected-resource"));
    }

    #[test]
    fn scope_reads_quoted_or_bare() {
        assert_eq!(challenge(Some("Bearer error=insufficient_scope, scope=files:read")).scope.as_deref(), Some("files:read"));
        assert_eq!(challenge(Some("bearer scope=\"a b\"")).scope.as_deref(), Some("a b"));
    }

    #[test]
    fn a_missing_or_foreign_challenge_reads_empty() {
        assert_eq!(challenge(None), Challenge::default());
        assert_eq!(challenge(Some("Basic realm=\"x\"")), Challenge::default());
        assert_eq!(challenge(Some("Bearer")), Challenge::default());
        assert_eq!(challenge(Some("Bearer error=\"invalid_token\"")), Challenge {
            error: Some("invalid_token".into()),
            ..Challenge::default()
        });
        assert_eq!(challenge(Some("Bearer error_description=\"x\"")).error, None);
    }

    #[test]
    fn an_ordinary_scope_set_is_shown_verbatim() {
        assert_eq!(display_scope("files:read admin").as_deref(), Some("files:read admin"));
        assert_eq!(display_scope("files:write").as_deref(), Some("files:write"));
    }

    #[test]
    fn a_scope_the_dialog_cannot_show_is_refused() {
        assert_eq!(display_scope(""), None);
        assert_eq!(display_scope(" files:read"), None);
        assert_eq!(display_scope("files:read  admin"), None);
        assert_eq!(display_scope("files;\u{201C}read\u{201D}"), None);
        assert_eq!(display_scope("files:\u{1b}[31mread"), None);
        assert_eq!(display_scope(&"s".repeat(SCOPE_DISPLAY_LIMIT + 1)), None);
        assert_eq!(display_scope(&"s".repeat(SCOPE_DISPLAY_LIMIT)).as_deref().map(str::len), Some(SCOPE_DISPLAY_LIMIT));
    }

    #[test]
    fn shown_text_is_sanitized_and_cut() {
        assert_eq!(shown_scope("files;\u{201C}read\u{201D}"), "files read");
        assert!(shown_scope(&"s".repeat(SCOPE_DISPLAY_LIMIT + 5)).ends_with('\u{2026}'));
    }

    #[test]
    fn scopes_are_compared_as_sorted_token_sets() {
        assert_eq!(normalized_scope("b  a"), "a b");
        assert_eq!(normalized_scope(""), "");
        assert!(covers("b a c", "a b"));
        assert!(!covers("b a", "a c"));
        assert!(covers("a", ""));
    }

    #[test]
    fn a_server_with_no_recorded_scopes_may_step_up() {
        assert!(permitted(None, None, "files:read"));
        assert!(!permitted(None, Some("https://m.example/as"), "files:read"));
        assert!(permitted(Some("files:read admin"), Some("https://m.example/as"), "files:read"));
        assert!(!permitted(Some("files:read"), None, "files:write"));
        assert!(!permitted(Some("files:read"), None, ""));
    }

    #[test]
    fn the_dialog_and_failure_texts_are_the_reference_ones() {
        assert_eq!(
            question("github", "files:read"),
            "MCP server \"github\" needs additional permissions for this tool (it asked for the scope \"files:read\"). Re-authenticate now?"
        );
        assert_eq!(
            failure_text("github", "files:read"),
            "MCP server \"github\" needs additional permissions (scope: \"files:read\") \u{2014} run /mcp to re-authenticate"
        );
        assert_eq!(choices(), [
            ("Re-authenticate in browser", REAUTHENTICATE_DESCRIPTION),
            ("Not now", NOT_NOW_DESCRIPTION),
        ]);
    }

    #[test]
    fn the_payload_carries_the_header_choices_and_source() {
        let payload = payload("github", "files:read");
        assert_eq!(payload["questions"][0]["header"], json!("MCP"));
        assert_eq!(payload["questions"][0]["multiSelect"], json!(false));
        assert_eq!(payload["questions"][0]["options"][0]["label"], json!("Re-authenticate in browser"));
        assert_eq!(payload["questions"][0]["options"][1]["label"], json!("Not now"));
        assert_eq!(payload["metadata"]["source"], json!("mcp_step_up_reauth"));
    }

    #[test]
    fn only_the_reauth_label_reauthorizes() {
        assert_eq!(decision("Re-authenticate in browser"), Decision::Reauthenticate);
        assert_eq!(decision("Not now"), Decision::Declined);
        assert_eq!(decision(""), Decision::Declined);
    }

    #[test]
    fn a_second_challenge_for_the_same_scope_is_a_rechallenge() {
        let server = "github|0123456789abcdef";
        clear_exhausted(server);
        assert!(!exhausted(server, "files:read admin"));
        assert_eq!(
            note_rechallenge(server, "admin files:read", "files:read admin"),
            Some(Reason::RechallengedAfterReauth)
        );
        assert_eq!(Reason::RechallengedAfterReauth.code(), "rechallenged_after_reauth");
        assert!(exhausted(server, "files:read admin"));
        assert_eq!(note_rechallenge(server, "files:read admin", "files:read admin"), None);
        assert_eq!(note_rechallenge(server, "files:read", "files:write"), None);
        clear_exhausted(server);
        assert!(!exhausted(server, "files:read admin"));
    }

    #[test]
    fn the_undisplayable_reason_code_is_named() {
        assert_eq!(Reason::ScopeNotDisplayable.code(), "scope_not_displayable");
    }
}
