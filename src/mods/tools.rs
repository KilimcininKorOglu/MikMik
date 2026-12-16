use std::sync::{Arc, Mutex, Weak};

use serde_json::{json, Value};

use super::engine::Answer;

#[derive(Clone)]
pub(crate) struct Binding {
    rt: Weak<crate::tools::Runtime>,
    opts: crate::agent::RunOptions,
    tx: tokio::sync::mpsc::UnboundedSender<crate::agent::AgentEvent>,
    handle: tokio::runtime::Handle,
}

static BOUND: Mutex<Option<Binding>> = Mutex::new(None);

pub(crate) fn bind(rt: &Arc<crate::tools::Runtime>, opts: &crate::agent::RunOptions, tx: &tokio::sync::mpsc::UnboundedSender<crate::agent::AgentEvent>) {
    let Ok(handle) = tokio::runtime::Handle::try_current() else { return };
    let binding = Binding { rt: Arc::downgrade(rt), opts: opts.clone(), tx: tx.clone(), handle };
    *BOUND.lock().unwrap_or_else(|error| error.into_inner()) = Some(binding);
}

fn bound(plugin: &str, op: &str) -> Result<(Binding, Arc<crate::tools::Runtime>), String> {
    let binding = BOUND.lock().unwrap_or_else(|error| error.into_inner()).clone();
    binding.and_then(|binding| binding.rt.upgrade().map(|rt| (binding, rt))).ok_or_else(|| {
        format!("{plugin}: $.{op} is not available in this mode: no session is bound in this process (the REPL has not mounted and no headless session is built); catch it and carry on")
    })
}

pub(crate) fn session() -> Option<(Arc<crate::tools::Runtime>, crate::agent::RunOptions, tokio::sync::mpsc::UnboundedSender<crate::agent::AgentEvent>)> {
    let binding = BOUND.lock().unwrap_or_else(|error| error.into_inner()).clone()?;
    let rt = binding.rt.upgrade()?;
    Some((rt, binding.opts, binding.tx))
}

pub(crate) enum ModCall {
    Ran(crate::tools::ToolOutput),
    Denied(String),
}

pub(super) fn answer(plugin: String, op: String, args: Value, done: Box<dyn FnOnce(Answer) + Send>) {
    let (binding, rt) = match bound(&plugin, &op) {
        Ok(bound) => bound,
        Err(error) => return done(Err(error)),
    };
    let spawned = std::thread::Builder::new().name("hooks-tool".into()).spawn(move || {
        let handle = binding.handle.clone();
        done(handle.block_on(run(&binding, &rt, &plugin, &op, args)));
    });
    if let Err(error) = spawned {
        crate::skills::debug_log_at("ERROR", &format!("$.tool: no thread to run it on ({error})"));
    }
}

async fn run(binding: &Binding, rt: &Arc<crate::tools::Runtime>, plugin: &str, op: &str, args: Value) -> Answer {
    match op {
        "tool.list" => Ok(Some(list(binding, rt))),
        "tool.check" => check(binding, rt, plugin, &args).map(Some),
        "tool.call" => call(binding, rt, plugin, &args).await.map(Some),
        "mcp.call" => mcp_call(binding, rt, plugin, &args).await.map(Some),
        "mcp.connect" => mcp_connect(plugin, &args).await.map(Some),
        _ => Err(format!("{plugin}: $.{op} is not available here")),
    }
}

const DESCRIPTION_LIMIT: usize = 300;

fn head(text: &str) -> String {
    let mut units = 0;
    let mut out = String::new();
    for ch in text.chars() {
        units += ch.len_utf16();
        if units > DESCRIPTION_LIMIT {
            break;
        }
        out.push(ch);
    }
    out
}

fn list(binding: &Binding, rt: &crate::tools::Runtime) -> Value {
    let tools = &binding.opts.tools;
    Value::Array(tools.iter().filter(|tool| crate::tools::available(rt, tools, &tool.name)).map(|tool| json!({
        "name": tool.name,
        "description": head(&tool.description),
        "mcp": crate::permissions::is_mcp(&tool.name),
    })).collect())
}

fn missing(plugin: &str, op: &str, tool: &str) -> String {
    format!("{plugin}: $.{op}: no tool named \"{tool}\" in this session")
}

fn check(binding: &Binding, rt: &crate::tools::Runtime, plugin: &str, args: &Value) -> Result<Value, String> {
    let tool = args.get("tool").and_then(Value::as_str).unwrap_or_default();
    let Some(input) = args.get("input").filter(|input| input.is_object()) else {
        return Err(format!("{plugin}: $.tool.check: input is the tool's arguments, an object"));
    };
    if !crate::tools::available(rt, &binding.opts.tools, tool) {
        return Err(missing(plugin, "tool.check", tool));
    }
    let input = crate::tools::coerce_input(tool, input).unwrap_or_else(|| input.clone());
    Ok(verdict(rt, tool, &input))
}

pub(crate) fn verdict(rt: &crate::tools::Runtime, tool: &str, input: &Value) -> Value {
    let policy = rt.policy.lock().unwrap_or_else(|error| error.into_inner());
    let cwd = rt.cwd();
    let verdict = policy.judge_at_with_host(&cwd, tool, input, false);
    let (mut made, rule) = match verdict {
        crate::permissions::Verdict::Allow(_) => (json!({ "decision": "allow" }), None),
        crate::permissions::Verdict::Deny(denial) => (json!({ "decision": "deny", "reason": denial.message }), policy.matched_rule(&cwd, tool, input, true)),
        crate::permissions::Verdict::Ask | crate::permissions::Verdict::Classify => (json!({ "decision": "ask" }), policy.matched_rule(&cwd, tool, input, false)),
    };
    if let Some(rule) = rule {
        made["rule"] = json!(rule);
    }
    made
}

fn answered(made: ModCall) -> Value {
    match made {
        ModCall::Denied(reason) => json!({ "deny": reason }),
        ModCall::Ran(output) => {
            let mut answer = json!({ "result": output.result.clone().unwrap_or(Value::Null), "text": output.content });
            if output.is_error {
                answer["isError"] = json!(true);
            }
            answer
        }
    }
}

async fn call(binding: &Binding, rt: &Arc<crate::tools::Runtime>, plugin: &str, args: &Value) -> Result<Value, String> {
    let tool = args.get("tool").and_then(Value::as_str).unwrap_or_default().to_string();
    if args.get("consent").is_some_and(|consent| !consent.is_string()) {
        return Err(format!("{plugin}: $.tool.call: consent, when given, is a string"));
    }
    let input = super::tool_arguments(args);
    crate::agent::execute_mod_tool(rt, &binding.opts, &binding.tx, plugin, "$.tool.call", &tool, input).await.map(answered)
}

fn mcp_names(server: &str, tool: &str) -> [String; 2] {
    [format!("mcp__{}__{}", crate::mcp::sanitize(server), crate::mcp::sanitize(tool)), format!("mcp__{server}__{tool}")]
}

async fn mcp_call(binding: &Binding, rt: &Arc<crate::tools::Runtime>, plugin: &str, args: &Value) -> Result<Value, String> {
    let server = args.get("server").and_then(Value::as_str).unwrap_or_default();
    let tool = args.get("tool").and_then(Value::as_str).unwrap_or_default();
    let arguments = args.get("args").filter(|args| args.is_object()).cloned().unwrap_or_else(|| json!({}));
    let names = mcp_names(server, tool);
    let Some(name) = names.iter().find(|name| crate::tools::available(rt, &binding.opts.tools, name)) else {
        let mut servers: Vec<&str> = binding.opts.tools.iter().filter_map(|tool| tool.name.strip_prefix("mcp__")).filter_map(|rest| rest.split("__").next()).collect();
        servers.dedup();
        let servers = if servers.is_empty() { "none".to_string() } else { servers.join(", ") };
        crate::skills::debug_log_line(&format!("$.mcp.call ({plugin}): no tool \"{tool}\" on a server named \"{server}\"; servers with tools: {servers}"));
        return Err(format!("{plugin}: $.mcp.call: no connected MCP tool \"{tool}\" on a server named \"{server}\""));
    };
    let started = std::time::Instant::now();
    let keys: Vec<&str> = arguments.as_object().into_iter().flatten().map(|(key, _)| key.as_str()).collect();
    crate::skills::debug_log_line(&format!("$.mcp.call ({plugin}): {name} ({})", if keys.is_empty() { "no args".to_string() } else { keys.join(", ") }));
    let made = crate::agent::execute_mod_tool(rt, &binding.opts, &binding.tx, plugin, "$.mcp.call", name, arguments).await?;
    let output = match made {
        ModCall::Denied(reason) => return Err(format!("{plugin}: $.mcp.call({server}, {tool}) refused: {reason}")),
        ModCall::Ran(output) => output,
    };
    let content = match output.blocks.clone().or_else(|| output.result.clone()) {
        Some(Value::Array(blocks)) => Value::Array(blocks),
        _ => json!([{ "type": "text", "text": output.content }]),
    };
    let count = content.as_array().map_or(0, Vec::len);
    crate::skills::debug_log_line(&format!(
        "$.mcp.call ({plugin}): {name} answered in {}ms: {count} block(s){}",
        started.elapsed().as_millis(), if output.is_error { ", isError" } else { "" },
    ));
    Ok(json!({ "content": content, "isError": output.is_error }))
}

fn refusal(plugin: &str, reason: &str, message: String) -> Value {
    crate::skills::debug_log_line(&format!("$.mcp.connect ({plugin}): {reason}: {message}"));
    json!({ "isConnected": false, "reason": reason, "message": message })
}

const CONNECT_WAIT_MS: u64 = 30_000;

async fn mcp_connect(plugin: &str, args: &Value) -> Result<Value, String> {
    let server = args.get("server").and_then(Value::as_str).unwrap_or_default().to_string();
    let started = std::time::Instant::now();
    loop {
        let Some(status) = crate::mcp::status_of(&server) else {
            return Ok(refusal(plugin, "failed", format!("The MCP server \"{server}\" is not in this session.")));
        };
        match status.as_str() {
            "connected" | "cached" => {
                crate::skills::debug_log_line(&format!("$.mcp.connect ({plugin}): {server}: listed"));
                return Ok(json!({ "isConnected": true, "server": server }));
            }
            "needs-auth" => return Ok(refusal(plugin, "auth", format!("The MCP server \"{server}\" needs you to sign in; run /mcp to authenticate."))),
            "disabled" => return Ok(refusal(plugin, "disabled", format!("The MCP server \"{server}\" is turned off in this session."))),
            "failed" => {
                let why = crate::mcp::failed_servers().into_iter()
                    .find(|row| row.get("name").and_then(Value::as_str) == Some(server.as_str()))
                    .and_then(|row| row.get("error").and_then(Value::as_str).map(str::to_string))
                    .unwrap_or_else(|| "no reason given".into());
                return Ok(refusal(plugin, "failed", format!("The MCP server \"{server}\" did not connect: {why}.")));
            }
            _ if started.elapsed().as_millis() as u64 >= CONNECT_WAIT_MS => {
                return Ok(refusal(plugin, "failed", format!("The MCP server \"{server}\" did not connect within {CONNECT_WAIT_MS}ms.")));
            }
            _ => tokio::time::sleep(std::time::Duration::from_millis(100)).await,
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_listed_description_keeps_its_first_300_units_and_whole_pairs() {
        let text = format!("{}\u{1F600}tail", "a".repeat(299));
        assert_eq!(super::head(&text), "a".repeat(299));
        assert_eq!(super::head("short"), "short");
    }
}
