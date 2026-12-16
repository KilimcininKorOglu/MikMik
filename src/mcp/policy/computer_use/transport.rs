use super::{session::Approvals, *};
use serde_json::json;
use tokio::sync::mpsc::{unbounded_channel, UnboundedSender};

fn tools() -> Vec<Value> {
    super::session::catalog(background_offered(), super::session::installed_block())
}

fn protocol(method: &str, params: &Value, enabled: impl FnOnce() -> bool) -> Option<Value> {
    Some(match method {
        "initialize" => json!({"protocolVersion":crate::mcp_serve::negotiated_protocol(params),"capabilities":{"tools":{},"logging":{}},
            "serverInfo":{"name":SERVER,"version":"0.3.0"}}),
        "ping" | "logging/setLevel" => json!({}),
        "tools/list" => json!({"tools":if enabled() { tools() } else { Vec::new() }}),
        _ => return None,
    })
}

fn response(id: &Value, result: Option<Value>) -> Value {
    match result {
        Some(value) => json!({"result":value,"jsonrpc":"2.0","id":id}),
        None => json!({"jsonrpc":"2.0","id":id,"error":{"code":-32601,"message":"Method not found"}}),
    }
}

// The standalone transport has no terminal session or permission context.
pub(crate) fn standalone() -> i32 {
    use std::io::{BufRead, Write};
    let mut output = io::stdout().lock();
    let mut input = io::BufReader::new(io::stdin().lock());
    let mut line = String::new();
    let mut pending = Vec::new();
    loop {
        line.clear();
        let Ok(count) = input.read_line(&mut line) else { return 1 };
        if count == 0 { return 0; }
        if let Ok(message) = serde_json::from_str::<Value>(&line) {
            if let Some((reply, immediate)) = standalone_reply(&message) {
                // Unknown methods fail synchronously, ahead of the handlers
                // scheduled by other requests in the same read.
                if immediate {
                    if writeln!(output, "{reply}").is_err() { return 1; }
                } else {
                    pending.push(reply);
                }
            }
        }
        if !input.buffer().contains(&b'\n') {
            for reply in pending.drain(..) {
                if writeln!(output, "{reply}").is_err() { return 1; }
            }
            if output.flush().is_err() { return 1; }
        }
    }
}

fn standalone_reply(message: &Value) -> Option<(Value, bool)> {
    let id = message.get("id")?;
    let method = message["method"].as_str()?;
    let result = if method == "tools/call" {
        Some(json!({"content":[{"type":"text","text":"This computer-use server instance is not wired to a session. Per-session app permissions are not available on this code path."}],"isError":true}))
    } else {
        protocol(method, &message["params"], || {
            cfg!(target_os = "macos") && !unsupported_macos() && config::has_claude_ai_account()
                && eligibility(&config::read_global_root(), crate::oauth::load().and_then(|o| o.subscription_type).as_deref()).is_some()
        })
    };
    let immediate = result.is_none();
    Some((response(id, result), immediate))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn computer_use_background_only_exposes_window_actions_when_available() {
        let foreground = super::super::session::catalog(false, None);
        assert!(foreground.iter().any(|tool| tool["name"] == "screenshot"));
        assert!(!foreground.iter().any(|tool| tool["name"].as_str().unwrap().starts_with("app_")));
        let background = super::super::session::catalog(true, None);
        let key = background.iter().find(|tool| tool["name"] == "app_key").unwrap();
        assert_eq!(key["inputSchema"]["required"], json!(["app", "combo"]));
        assert!(background.iter().any(|tool| tool["name"] == "release_full_control"));
    }

    #[test]
    fn computer_use_standalone_negotiates_protocol_and_preserves_wire_order() {
        let request = json!({"jsonrpc":"2.0","method":"initialize","params":{"protocolVersion":"1999-01-01","capabilities":{},"clientInfo":{"name":"probe","version":"1"}},"id":0});
        let (reply, immediate) = standalone_reply(&request).unwrap();
        assert!(!immediate);
        assert_eq!(reply.to_string(), r#"{"result":{"protocolVersion":"2025-11-25","capabilities":{"tools":{},"logging":{}},"serverInfo":{"name":"computer-use","version":"0.3.0"}},"jsonrpc":"2.0","id":0}"#);
        let (reply, immediate) = standalone_reply(&json!({"jsonrpc":"2.0","method":"does/not/exist","params":{},"id":2})).unwrap();
        assert!(immediate);
        assert_eq!(reply.to_string(), r#"{"jsonrpc":"2.0","id":2,"error":{"code":-32601,"message":"Method not found"}}"#);
    }

    #[test]
    fn computer_use_standalone_never_borrows_terminal_grants() {
        let request = json!({"jsonrpc":"2.0","method":"tools/call","params":{"name":"list_granted_applications","arguments":{}},"id":3});
        let (reply, _) = standalone_reply(&request).unwrap();
        assert_eq!(reply.to_string(), r#"{"result":{"content":[{"type":"text","text":"This computer-use server instance is not wired to a session. Per-session app permissions are not available on this code path."}],"isError":true},"jsonrpc":"2.0","id":3}"#);
    }
}

pub(in crate::mcp) fn start(responses: UnboundedSender<Value>) -> Result<UnboundedSender<Value>> {
    let (account, _) = local_account().context(UNAVAILABLE)?;
    ensure!(!mcp::disabled_for_project(SERVER), "{UNAVAILABLE}");
    let (writes, mut incoming) = unbounded_channel::<Value>();
    tokio::spawn(async move {
        let mut grants = Approvals::default();
        let mut queue = std::collections::VecDeque::new();
        'serve: loop {
            let message = match queue.pop_front() {
                Some(message) => message,
                None => match incoming.recv().await {
                    Some(message) => message,
                    None => break,
                },
            };
            let Some(id) = message.get("id") else { continue };
            let params = &message["params"];
            let Some(method) = message["method"].as_str() else { continue };
            let result = if method == "tools/call" {
                let call = grants.call(&account, params);
                tokio::pin!(call);
                let outcome = loop {
                    tokio::select! {
                        biased;
                        next = incoming.recv() => {
                            let Some(next) = next else { return };
                            if next["method"] == "notifications/cancelled" {
                                let cancelled = &next["params"]["requestId"];
                                if cancelled == id { continue 'serve; }
                                queue.retain(|request: &Value| request.get("id") != Some(cancelled));
                            } else if next.get("id").is_some() {
                                queue.push_back(next);
                            }
                        }
                        outcome = &mut call => break outcome,
                    }
                };
                // 2.1.346 hands the session only the content of an answer
                // (337 `Fe`), so a refusal reads like any other result.
                Some(match outcome {
                    Ok(value) if value["content"].is_array() => value,
                    Ok(value) => json!({"content":[{"type":"text","text":value.as_str().map(str::to_owned).unwrap_or_else(|| value.to_string())}]}),
                    Err(error) => json!({"content":[{"type":"text","text":error.to_string()}]}),
                })
            } else {
                protocol(method, params, || local_account().is_some_and(|(key, _)| key == account))
            };
            if responses.send(response(id, result)).is_err() { break; }
        }
    });
    Ok(writes)
}
