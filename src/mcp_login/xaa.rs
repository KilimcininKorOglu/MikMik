use crate::console;
use crate::mcp_oauth::xaa as engine;

const XAA_HELP: &str = include_str!("../../assets/mcp_xaa_help.txt");
const SETUP_HELP: &str = include_str!("../../assets/mcp_xaa_setup_help.txt");
const LOGIN_HELP: &str = include_str!("../../assets/mcp_xaa_login_help.txt");
const SHOW_HELP: &str = include_str!("../../assets/mcp_xaa_show_help.txt");
const CLEAR_HELP: &str = include_str!("../../assets/mcp_xaa_clear_help.txt");

pub fn enabled() -> bool {
    crate::env_registry::env_bool("CLAUDE_CODE_ENABLE_XAA")
}

pub fn help(sub: &str) -> Option<&'static str> {
    Some(match sub {
        "setup" => SETUP_HELP,
        "login" => LOGIN_HELP,
        "show" => SHOW_HELP,
        "clear" => CLEAR_HELP,
        _ => return None,
    })
}

pub fn group_help() -> &'static str {
    XAA_HELP
}

fn out(text: &str) -> i32 {
    println!("{text}");
    0
}

fn fail(text: &str) -> i32 {
    console::cli_error!("{text}");
    1
}

#[derive(Default)]
struct Parsed {
    values: Vec<(&'static str, String)>,
    flags: Vec<&'static str>,
}

impl Parsed {
    fn value(&self, name: &str) -> Option<&str> {
        self.values.iter().rev().find(|(key, _)| *key == name).map(|(_, value)| value.as_str())
    }

    fn flag(&self, name: &str) -> bool {
        self.flags.contains(&name)
    }
}

fn parse(args: &[String], valued: &[(&'static str, &'static str)], flags: &[&'static str]) -> Result<Parsed, String> {
    let mut parsed = Parsed::default();
    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        if arg == "--" {
            break;
        }
        if let Some(rest) = arg.strip_prefix("--") {
            let (name, inline) = match rest.split_once('=') {
                Some((name, value)) => (name, Some(value.to_string())),
                None => (rest, None),
            };
            if let Some((key, flag)) = valued.iter().find(|(key, _)| *key == name) {
                let value = match inline {
                    Some(value) => value,
                    None => {
                        i += 1;
                        match args.get(i) {
                            Some(value) => value.clone(),
                            None => return Err(format!("error: option '{flag}' argument missing")),
                        }
                    }
                };
                parsed.values.push((*key, value));
            } else if let Some(flag) = flags.iter().find(|flag| **flag == name) {
                parsed.flags.push(*flag);
            } else {
                return Err(format!("error: unknown option '{arg}'"));
            }
        } else if arg.starts_with('-') && arg.len() > 1 {
            return Err(format!("error: unknown option '{arg}'"));
        }
        i += 1;
    }
    Ok(parsed)
}

pub async fn run(rest: &[String]) -> i32 {
    let Some((sub, args)) = rest.split_first() else {
        eprint!("{XAA_HELP}");
        return 1;
    };
    if args.iter().any(|arg| arg == "--help" || arg == "-h") {
        if let Some(text) = help(sub) {
            print!("{text}");
            return 0;
        }
    }
    match sub.as_str() {
        "--help" | "-h" => {
            print!("{XAA_HELP}");
            0
        }
        "help" => match args.first().map(String::as_str).and_then(help) {
            Some(text) => {
                print!("{text}");
                0
            }
            None if args.is_empty() => {
                print!("{XAA_HELP}");
                0
            }
            None => {
                eprint!("{XAA_HELP}");
                1
            }
        },
        "setup" => setup(args).await,
        "login" => login(args).await,
        "show" => match parse(args, &[], &[]) {
            Ok(_) => show(),
            Err(message) => fail(&message),
        },
        "clear" => match parse(args, &[], &[]) {
            Ok(_) => clear(),
            Err(message) => fail(&message),
        },
        other if other.starts_with('-') => fail(&format!("error: unknown option '{other}'")),
        other => fail(&format!("error: unknown command '{other}'")),
    }
}

fn loopback(host: &str) -> bool {
    matches!(host, "localhost" | "127.0.0.1" | "::1" | "[::1]")
}

async fn setup(args: &[String]) -> i32 {
    let parsed = match parse(args, &[("issuer", "--issuer <url>"), ("client-id", "--client-id <id>"), ("callback-port", "--callback-port <port>")], &["client-secret"]) {
        Ok(parsed) => parsed,
        Err(message) => return fail(&message),
    };
    let Some(issuer) = parsed.value("issuer").map(str::to_string) else {
        return fail("error: required option '--issuer <url>' not specified");
    };
    let Some(client_id) = parsed.value("client-id").map(str::to_string) else {
        return fail("error: required option '--client-id <id>' not specified");
    };
    let Ok(url) = reqwest::Url::parse(&issuer) else {
        return fail(&format!("Error: --issuer must be a valid URL (got \"{issuer}\")"));
    };
    let host = url.host_str().unwrap_or("");
    if url.scheme() != "https" && !(url.scheme() == "http" && loopback(host)) {
        let shown_host = match url.port() {
            Some(port) => format!("{host}:{port}"),
            None => host.to_string(),
        };
        return fail(&format!("Error: --issuer must use https:// (got \"{}://{shown_host}\")", url.scheme()));
    }
    let callback_port = match parsed.value("callback-port").filter(|port| !port.is_empty()) {
        Some(text) => match crate::js_port_number(text).and_then(|port| u16::try_from(port).ok()) {
            Some(port) => Some(port),
            None => return fail("Error: --callback-port must be a whole number from 1 to 65535"),
        },
        None => None,
    };
    let secret = if parsed.flag("client-secret") {
        match crate::runtime_env::var("MCP_XAA_IDP_CLIENT_SECRET").ok().filter(|secret| !secret.is_empty()) {
            Some(secret) => Some(secret),
            None => return fail("Error: --client-secret needs MCP_XAA_IDP_CLIENT_SECRET to be set"),
        }
    } else {
        None
    };
    let previous = engine::idp_config();
    let mut entry = serde_json::Map::new();
    entry.insert("issuer".into(), serde_json::json!(issuer));
    entry.insert("clientId".into(), serde_json::json!(client_id));
    if let Some(port) = callback_port {
        entry.insert("callbackPort".into(), serde_json::json!(port));
    }
    if let Err(error) = crate::config::transact_user_settings(|settings| {
        settings.insert("xaaIdp".into(), serde_json::Value::Object(entry));
        Ok(())
    }) {
        return fail(&format!("Couldn't save settings: {error}"));
    }
    if let Some(previous) = previous {
        if engine::issuer_key(&previous.issuer) != engine::issuer_key(&issuer) || previous.client_id != client_id {
            engine::clear_id_token(&previous.issuer);
            engine::clear_client_secret(&previous.issuer);
        }
    }
    if let Some(secret) = secret {
        if let Err(warning) = engine::save_client_secret(&issuer, &secret) {
            let warning = if warning.is_empty() { String::new() } else { format!(" \u{2014} {warning}") };
            return fail(&format!("Error: settings saved, but couldn't save the client secret to the keychain{warning}. Re-run with --client-secret once keychain is available."));
        }
    }
    out(&format!("XAA IdP connection configured for {issuer}"))
}

async fn login(args: &[String]) -> i32 {
    let parsed = match parse(args, &[("id-token", "--id-token <jwt>")], &["force"]) {
        Ok(parsed) => parsed,
        Err(message) => return fail(&message),
    };
    let Some(idp) = engine::idp_config() else {
        return fail("Error: no XAA IdP connection. Run 'mikmik mcp xaa setup' first.");
    };
    if let Some(token) = parsed.value("id-token").filter(|token| !token.is_empty()) {
        return match engine::save_id_token_from_jwt(&idp.issuer, token) {
            Ok(expires_at) => {
                let at = chrono::DateTime::from_timestamp_millis(expires_at).map(|at| at.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)).unwrap_or_default();
                out(&format!("id_token cached for {} (expires {at})", idp.issuer))
            }
            Err(error) => fail(&format!("Couldn't save id_token: {error}")),
        };
    }
    if parsed.flag("force") {
        engine::clear_id_token(&idp.issuer);
    }
    if engine::cached_id_token(&idp.issuer).is_some() {
        return out(&format!("Already logged in to {} (cached id_token still valid). Use --force to re-login.", idp.issuer));
    }
    println!("Opening browser for IdP login at {}\u{2026}", idp.issuer);
    let request = engine::LoginRequest {
        issuer: idp.issuer.clone(),
        client_id: idp.client_id.clone(),
        client_secret: engine::client_secret(&idp.issuer),
        callback_port: idp.callback_port,
        on_authorization_url: std::sync::Arc::new(|url: String| {
            use std::io::Write;
            let mut stdout = std::io::stdout();
            let _ = writeln!(stdout, "If the browser did not open, visit:\n  \u{1b}]8;;{url}\u{7}{url}\u{1b}]8;;\u{7}");
            let _ = stdout.flush();
        }),
        skip_browser_open: false,
        cancel: None,
    };
    match engine::acquire_id_token(request).await {
        Ok(_) => out("Logged in. MCP servers with --xaa will now authenticate silently."),
        Err(error) => fail(&format!("Couldn't log in to the IdP: {error}")),
    }
}

fn show() -> i32 {
    let Some(idp) = engine::idp_config() else {
        return out("No XAA IdP connection configured.");
    };
    let secret = engine::client_secret(&idp.issuer).is_some();
    let logged_in = engine::cached_id_token(&idp.issuer).is_some();
    println!("Issuer:        {}", idp.issuer);
    println!("Client ID:     {}", idp.client_id);
    if let Some(port) = idp.callback_port {
        println!("Callback port: {port}");
    }
    println!("Client secret: {}", if secret { "(stored in keychain)" } else { "(not set \u{2014} PKCE-only)" });
    println!("Logged in:     {}", if logged_in { "yes (id_token cached)" } else { "no \u{2014} run 'mikmik mcp xaa login'" });
    0
}

fn clear() -> i32 {
    let previous = engine::idp_config();
    if let Err(error) = crate::config::transact_user_settings(|settings| {
        settings.shift_remove("xaaIdp");
        Ok(())
    }) {
        return fail(&format!("Couldn't save settings: {error}"));
    }
    if let Some(previous) = previous {
        engine::clear_id_token(&previous.issuer);
        engine::clear_client_secret(&previous.issuer);
    }
    out("XAA IdP connection cleared")
}
