pub(crate) mod connectors;
pub(crate) mod xaa;

use std::collections::BTreeSet;
use std::io::{IsTerminal, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use serde_json::Value;

use crate::console;
use crate::mcp::{self, ServerConfig};
use crate::mcp_oauth;

const BLOCKED_HOSTS: [&str; 3] = ["microsoft365.mcp.claude.com", "gmail.mcp.claude.com", "gcal.mcp.claude.com"];
const PASTE_PROMPT: &str = "Or paste the redirect URL here: ";
const PENDING_NOTE: &str = ".mcp.json servers are awaiting approval \u{2014} run `claude` in this directory to review them.";

enum Kind {
    Unsupported,
    AnthropicHosted(String),
    OAuth,
}

enum FirstParty {
    StaticHeader,
    ClaudeLogin,
    DesignLogin,
}

fn lookup(cwd: &Path, name: &str) -> Result<ServerConfig, ()> {
    let mut servers = mcp::load_servers(cwd, &[]);
    let choices = mcp::McpjsonChoices::load(cwd);
    let mut pending = BTreeSet::new();
    let mut rejected = BTreeSet::new();
    let global = crate::config::read_global_root();
    let elsewhere = |server: &str| {
        global.get("mcpServers").and_then(|servers| servers.get(server)).is_some()
            || global
                .get("projects")
                .and_then(|projects| projects.get(crate::config::project_config_key(cwd)))
                .and_then(|project| project.get("mcpServers"))
                .and_then(|servers| servers.get(server))
                .is_some()
    };
    let project = mcp::project_mcp_json(cwd);
    for (server, entry) in project.as_ref().and_then(|value| value.get("mcpServers")).and_then(Value::as_object).into_iter().flatten() {
        if elsewhere(server) {
            continue;
        }
        if choices.disabled.contains(server) {
            rejected.insert(server.clone());
            if let Ok(config) = serde_json::from_value::<ServerConfig>(entry.clone()) {
                servers.entry(server.clone()).or_insert(config);
            }
        } else if !choices.approved(server) {
            pending.insert(server.clone());
        }
    }
    let Some(config) = servers.get(name).cloned() else {
        let listed: Vec<String> = servers.keys().filter(|server| !pending.contains(*server) && !rejected.contains(*server)).cloned().collect();
        let message = if !pending.is_empty() && listed.is_empty() {
            format!("No MCP server named \"{name}\". {PENDING_NOTE}")
        } else if pending.is_empty() {
            crate::mcp_not_found(name, &listed)
        } else {
            format!("{} ({PENDING_NOTE})", crate::mcp_not_found(name, &listed))
        };
        console::cli_error!("{message}");
        return Err(());
    };
    if rejected.contains(name) {
        console::cli_error!("\"{name}\" is from .mcp.json and was rejected. Run `claude mcp reset-project-choices` to review it again.");
        return Err(());
    }
    if pending.contains(name) {
        console::cli_error!("\"{name}\" is from .mcp.json and awaiting approval. Run `claude` in this directory to review it first.");
        return Err(());
    }
    Ok(config)
}

fn command_for(verb: &str, name: &str) -> Option<String> {
    let mut chars = name.chars();
    let safe = chars.next().is_some_and(|first| first.is_alphanumeric() || first == '_')
        && chars.all(|c| c.is_alphanumeric() || matches!(c, '_' | '.' | '@' | '-'));
    safe.then(|| format!("claude {verb} {name}"))
}

fn classify(cwd: &Path, name: &str, config: &ServerConfig) -> Kind {
    if !matches!(config.kind.as_deref().map(str::to_ascii_lowercase).as_deref(), Some("sse" | "http")) {
        return Kind::Unsupported;
    }
    let host = config
        .url
        .as_deref()
        .and_then(|url| reqwest::Url::parse(url).ok())
        .and_then(|url| url.host_str().map(|host| host.to_ascii_lowercase().trim_end_matches('.').to_string()));
    if host.is_some_and(|host| blocked_hosts().contains(&host)) {
        let quoted = mcp_oauth::quoted_name(name);
        let base = format!(
            "\"{quoted}\" is Anthropic-hosted and doesn't support local OAuth. Connect it via Settings \u{2192} Connectors on claude.ai (requires `claude auth login`), then it'll be available here automatically."
        );
        let remove = matches!(mcp::find_scope(cwd, name), Some("local" | "project" | "user")).then(|| command_for("mcp remove", name)).flatten();
        let message = match remove {
            Some(remove) => {
                let full = format!("{base} Remove the stale entry with: `{remove}`");
                if full.chars().count() <= 1024 { full } else { base }
            }
            None => base,
        };
        return Kind::AnthropicHosted(message);
    }
    Kind::OAuth
}

fn blocked_hosts() -> Vec<String> {
    let configured = crate::config::growthbook_feature("tengu_mcp_local_oauth_blocked_hosts")
        .and_then(|value| value.get("hosts").and_then(Value::as_array).cloned())
        .map(|hosts| hosts.iter().filter_map(Value::as_str).map(str::to_string).collect::<Vec<_>>())
        .filter(|hosts| !hosts.is_empty());
    configured
        .unwrap_or_else(|| BLOCKED_HOSTS.iter().map(|host| host.to_string()).collect())
        .into_iter()
        .map(|host| host.to_ascii_lowercase().trim_end_matches('.').to_string())
        .collect()
}

pub(crate) fn first_party_provider() -> bool {
    [
        "CLAUDE_CODE_USE_BEDROCK",
        "CLAUDE_CODE_USE_FOUNDRY",
        "CLAUDE_CODE_USE_ANTHROPIC_AWS",
        "CLAUDE_CODE_USE_ANTHROPIC_GOOGLE_CLOUD",
        "CLAUDE_CODE_USE_MANTLE",
        "CLAUDE_CODE_USE_VERTEX",
    ]
    .iter()
    .all(|name| crate::config::env_flag(name) != Some(true))
}

fn first_party_url(url: &str) -> Option<reqwest::Url> {
    let url = reqwest::Url::parse(url).ok()?;
    let anthropic = url.scheme() == "https" && url.host_str() == Some("api.anthropic.com") && url.port().is_none();
    let path = url.path();
    (anthropic && (path.starts_with("/v1/design/") || path.starts_with("/v1/claude/test/") || path == "/v1/pages/mcp")).then_some(url)
}

fn first_party(config: &ServerConfig) -> Option<FirstParty> {
    if config.headers.keys().any(|header| header.eq_ignore_ascii_case("authorization")) {
        return Some(FirstParty::StaticHeader);
    }
    let url = first_party_url(config.url.as_deref()?)?;
    if !first_party_provider() {
        return None;
    }
    if crate::oauth::load().is_some_and(|stored| !stored.access_token.is_empty()) {
        return Some(FirstParty::ClaudeLogin);
    }
    (url.path().starts_with("/v1/design/") && crate::design_login::stored_credential().is_some()).then_some(FirstParty::DesignLogin)
}

fn disabled(cwd: &Path, name: &str) -> bool {
    crate::config::read_global_root()
        .get("projects")
        .and_then(|projects| projects.get(crate::config::project_config_key(cwd)))
        .and_then(|project| project.get("disabledMcpServers"))
        .and_then(Value::as_array)
        .is_some_and(|names| names.iter().any(|entry| entry.as_str() == Some(name)))
}

fn visit(browser: bool, url: &str) -> String {
    let lead = if browser { "If the browser didn't open, visit:" } else { "Visit this URL to authorize:" };
    format!("{lead}\n  \u{1b}]8;;{url}\u{7}{url}\u{1b}]8;;\u{7}\n\n")
}

fn out(text: &str) {
    let mut stdout = std::io::stdout();
    let _ = stdout.write_all(text.as_bytes());
    let _ = stdout.flush();
}

enum Failure {
    NoTty,
    Cancelled,
    Other(String),
}

pub async fn login(name: &str, rest: &[String]) -> i32 {
    let browser = !rest.iter().any(|arg| arg == "--no-browser");
    let Ok(cwd) = std::env::current_dir() else { return 1 };
    let Ok(config) = lookup(&cwd, name) else { return 1 };
    match classify(&cwd, name, &config) {
        Kind::Unsupported => {
            console::cli_error!("\"{name}\" doesn't support OAuth login \u{2014} it's only available for HTTP and SSE servers.");
            return 1;
        }
        Kind::AnthropicHosted(message) => {
            console::cli_error!("{message}");
            return 1;
        }
        Kind::OAuth => {}
    }
    match first_party(&config) {
        Some(FirstParty::StaticHeader) => {
            console::cli_error!(
                "\"{name}\" authenticates with the `Authorization` header in its configuration, so there's no separate login. Update that header to change its credentials."
            );
            return 1;
        }
        Some(FirstParty::ClaudeLogin) => {
            console::cli_error!("\"{name}\" authenticates automatically with your Claude login. Run `claude login` if you're not signed in.");
            return 1;
        }
        Some(FirstParty::DesignLogin) => {
            console::cli_error!(
                "\"{name}\" authenticates automatically with your stored /design-login credential. Run /design-login from an interactive session to re-authorize it."
            );
            return 1;
        }
        None => {}
    }
    out(&format!("Starting authentication for \"{name}\"\u{2026}\n"));
    mcp_oauth::revoke_server_tokens_preserving_step_up(name, &config).await;

    let cancel = Arc::new(tokio::sync::Notify::new());
    let prompting = Arc::new(AtomicBool::new(false));
    let (no_tty_tx, mut no_tty_rx) = tokio::sync::oneshot::channel::<()>();
    let shown = prompting.clone();
    let hooks = mcp_oauth::FlowHooks {
        on_authorization_url: Arc::new(move |url: String| {
            out(&format!("{}Waiting for authorization\u{2026} (^C to cancel)\n", visit(browser, &url)));
            if shown.load(Ordering::SeqCst) {
                out(PASTE_PROMPT);
            }
        }),
        skip_browser_open: !browser,
    };
    let reader_cancel = cancel.clone();
    let reader_prompting = prompting.clone();
    let on_waiting: Box<dyn FnOnce(mcp_oauth::CallbackSubmitter) + Send> = Box::new(move |submit| {
        if !std::io::stdin().is_terminal() {
            let _ = no_tty_tx.send(());
            return;
        }
        if !std::io::stdout().is_terminal() {
            return;
        }
        reader_prompting.store(true, Ordering::SeqCst);
        crate::early_input::hand_over();
        std::thread::spawn(move || {
            use std::io::BufRead;
            let stdin = std::io::stdin();
            let mut line = String::new();
            loop {
                line.clear();
                match stdin.lock().read_line(&mut line) {
                    Ok(0) | Err(_) => {
                        reader_cancel.notify_one();
                        return;
                    }
                    Ok(_) => {
                        let pasted = line.trim();
                        if !pasted.is_empty() && submit(pasted) {
                            return;
                        }
                        if !pasted.is_empty() {
                            out("That doesn't look like a redirect URL for this sign-in \u{2014} paste the full address from the browser page this sign-in opened.\n");
                        }
                        out(PASTE_PROMPT);
                    }
                }
            }
        });
    });
    let flow = mcp_oauth::perform_flow(name, &config, hooks, cancel.clone(), Some(on_waiting));
    tokio::pin!(flow);
    let outcome = tokio::select! {
        biased;
        Ok(()) = &mut no_tty_rx => Err(Failure::NoTty),
        result = &mut flow => result.map_err(|error| {
            if error.downcast_ref::<mcp_oauth::AuthenticationCancelled>().is_some() {
                Failure::Cancelled
            } else {
                Failure::Other(error.to_string())
            }
        }),
    };
    if prompting.load(Ordering::SeqCst) {
        out("\n");
    }
    match outcome {
        Ok(()) => {
            mcp_oauth::forget_needs_auth(name);
            if disabled(&cwd, name) {
                println!("Authenticated with \"{name}\", but it's currently disabled. Enable it in /mcp for its tools to load.");
            } else {
                println!("Authenticated with \"{name}\". Its tools are now available in Claude Code.");
            }
            0
        }
        Err(Failure::NoTty) => {
            console::cli_error!(
                "Couldn't complete authentication for \"{name}\": this isn't an interactive terminal. Re-run in one \u{2014} e.g. `ssh -t` \u{2014} and paste the redirect URL when prompted."
            );
            1
        }
        Err(Failure::Cancelled) => 130,
        Err(Failure::Other(message)) => {
            console::cli_error!("Couldn't complete authentication for \"{name}\": {message}");
            1
        }
    }
}

pub async fn logout(name: &str) -> i32 {
    let Ok(cwd) = std::env::current_dir() else { return 1 };
    let Ok(config) = lookup(&cwd, name) else { return 1 };
    match classify(&cwd, name, &config) {
        Kind::Unsupported => {
            console::cli_error!("\"{name}\" doesn't use OAuth \u{2014} there are no stored credentials to clear.");
            1
        }
        Kind::AnthropicHosted(message) => {
            mcp_oauth::revoke_server_tokens(name, &config).await;
            println!("Cleared local credentials for \"{name}\". {message}");
            0
        }
        Kind::OAuth => {
            mcp_oauth::revoke_server_tokens(name, &config).await;
            let again = first_party(&config)
                .is_none()
                .then(|| command_for("mcp login", name))
                .flatten()
                .map(|command| format!(" Run `{command}` to authenticate again."))
                .unwrap_or_default();
            println!("Signed out of \"{name}\".{again}");
            0
        }
    }
}
