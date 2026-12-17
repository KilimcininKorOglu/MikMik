use std::io::{IsTerminal, Read, Write};

use serde_json::{json, Value};

const PROMPT: &str = "Enter OAuth client secret: ";
const NO_TTY: &str = "No TTY available to prompt for client secret. Set MCP_CLIENT_SECRET env var instead.";
const CANCELLED: &str = "Cancelled";

pub fn read() -> Result<String, String> {
    let stdin = std::io::stdin();
    // `process.env` as is: the value is not trimmed.
    resolve(crate::runtime_env::var("MCP_CLIENT_SECRET").ok(), stdin.is_terminal(), || {
        let raw = crossterm::terminal::enable_raw_mode().is_ok();
        let read = prompt(&mut stdin.lock(), &mut std::io::stderr());
        if raw {
            let _ = crossterm::terminal::disable_raw_mode();
        }
        read
    })
}

fn resolve(env: Option<String>, terminal: bool, ask: impl FnOnce() -> Result<String, String>) -> Result<String, String> {
    match env.filter(|secret| !secret.is_empty()) {
        Some(secret) => Ok(secret),
        None if !terminal => Err(NO_TTY.to_string()),
        None => ask(),
    }
}

fn prompt(input: &mut impl Read, out: &mut impl Write) -> Result<String, String> {
    let _ = out.write_all(PROMPT.as_bytes());
    let _ = out.flush();
    let mut secret = String::new();
    let mut buffer = [0u8; 4096];
    loop {
        let count = input.read(&mut buffer).map_err(|error| error.to_string())?;
        // A terminal in raw mode never closes its input; a closed one
        // leaves nothing to wait for.
        if count == 0 {
            return Err(CANCELLED.to_string());
        }
        let chunk = String::from_utf8_lossy(&buffer[..count]);
        match chunk.as_ref() {
            "\n" | "\r" => {
                let _ = out.write_all(b"\n");
                let _ = out.flush();
                return Ok(secret);
            }
            "\x03" => return Err(CANCELLED.to_string()),
            "\x7f" | "\x08" => {
                secret.pop();
            }
            typed => secret.push_str(typed),
        }
    }
}

fn server_key(name: &str, server: &Value) -> String {
    let config = crate::mcp::ServerConfig {
        kind: server.get("type").and_then(Value::as_str).map(str::to_string),
        url: server.get("url").and_then(Value::as_str).map(str::to_string),
        headers: server.get("headers").and_then(Value::as_object).map(|headers| {
            headers.iter().filter_map(|(key, value)| Some((key.clone(), value.as_str()?.to_string()))).collect()
        }).unwrap_or_default(),
        ..crate::mcp::ServerConfig::default()
    };
    crate::mcp_oauth::server_key(name, &config)
}

fn with_secret(root: &mut Value, key: &str, secret: &str) -> bool {
    let Some(object) = root.as_object_mut() else { return false };
    let configs = object.entry("mcpOAuthClientConfig").or_insert_with(|| json!({}));
    if !configs.is_object() {
        *configs = json!({});
    }
    configs[key] = json!({ "clientSecret": secret });
    true
}

pub fn save(name: &str, server: &Value, secret: &str) -> Result<(), String> {
    let key = server_key(name, server);
    crate::oauth::mutate_credentials(|root| with_secret(root, &key, secret)).map(drop).map_err(|error| error.to_string())
}

pub fn save_failure(warning: &str) -> String {
    let warning = if warning.is_empty() { String::new() } else { format!(" ({warning})") };
    format!("Server added, but the client secret couldn't be saved{warning}. Re-run with --client-secret once secure storage is available.")
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Keys(Vec<&'static [u8]>);

    impl Read for Keys {
        fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
            if self.0.is_empty() {
                return Ok(0);
            }
            let chunk = self.0.remove(0);
            buffer[..chunk.len()].copy_from_slice(chunk);
            Ok(chunk.len())
        }
    }

    #[test]
    fn the_variable_wins_and_no_terminal_refuses() {
        let never = || -> Result<String, String> { panic!("no prompt") };
        assert_eq!(resolve(Some("s3cret".into()), false, never), Ok("s3cret".to_string()));
        assert_eq!(resolve(Some(String::new()), false, never), Err("No TTY available to prompt for client secret. Set MCP_CLIENT_SECRET env var instead.".to_string()));
        assert_eq!(resolve(None, true, || Ok("typed".into())), Ok("typed".to_string()));
    }

    #[test]
    fn the_prompt_reads_keys_until_enter() {
        let mut out = Vec::new();
        let read = prompt(&mut Keys(vec![b"ab", b"x", b"\x7f", b"c-\xc3\xa9", b"\x08", b"\r"]), &mut out);
        assert_eq!(read, Ok("abc-".to_string()));
        assert_eq!(String::from_utf8(out).unwrap(), "Enter OAuth client secret: \n");
        let mut out = Vec::new();
        assert_eq!(prompt(&mut Keys(vec![b"a", b"\x03"]), &mut out), Err("Cancelled".to_string()));
        assert_eq!(String::from_utf8(out).unwrap(), "Enter OAuth client secret: ");
    }

    #[test]
    fn the_secret_replaces_only_this_servers_entry() {
        let key = server_key("srv", &json!({"type": "http", "url": "https://mcp.example/mcp", "oauth": {"clientId": "id"}}));
        assert_eq!(key, server_key("srv", &json!({"type": "http", "url": "https://mcp.example/mcp"})));
        assert_ne!(key, server_key("srv", &json!({"type": "http", "url": "https://mcp.example/mcp", "headers": {"X-Team": "a"}})));
        let mut root = json!({"mcpOAuthClientConfig": {"other|00": {"clientSecret": "keep"}, key.clone(): {"clientSecret": "old", "extra": 1}}});
        assert!(with_secret(&mut root, &key, "new"));
        assert_eq!(root["mcpOAuthClientConfig"], json!({"other|00": {"clientSecret": "keep"}, key: {"clientSecret": "new"}}));
        assert_eq!(save_failure(""), "Server added, but the client secret couldn't be saved. Re-run with --client-secret once secure storage is available.");
        assert_eq!(save_failure("locked"), "Server added, but the client secret couldn't be saved (locked). Re-run with --client-secret once secure storage is available.");
    }
}
