use std::io::{BufRead, Read, Write};
use std::path::Path;
use std::sync::mpsc;

use serde_json::{json, Map, Value};

use super::record::Verdict;
use super::relay::{self, RelayAddr};
use super::{expect, js, template, ABORT_MARKER};

pub(crate) const LOG_FIELD_LIMIT: usize = 16384;
const SPEC_LIMIT: u64 = 4_194_304;
const PROTOCOL_VERSIONS: [&str; 5] = ["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05", "2024-10-07"];

pub(crate) fn main(args: &[String]) -> i32 {
    match serve_spec(args.first().map(String::as_str), args.get(1).map(String::as_str)) {
        Ok(()) => 0,
        Err(message) => {
            eprintln!("--eval-mock-server: {message}");
            1
        }
    }
}

fn serve_spec(spec_path: Option<&str>, hash: Option<&str>) -> Result<(), String> {
    let Some(spec_path) = spec_path.filter(|path| !path.is_empty()) else {
        return Err("missing spec path".into());
    };
    let bytes = read_spec(Path::new(spec_path))?;
    if let Some(expected) = hash {
        if js::sha256_hex(&bytes) != expected {
            return Err("spec file does not match the hash the harness launched this stand-in with \u{2014} refusing to serve it".into());
        }
    }
    let text = String::from_utf8_lossy(&bytes).into_owned();
    let parsed: Value = serde_json::from_str(&text).map_err(|_| crate::argv_fast::js_parse_error(&text))?;
    let spec = Spec::parse(&parsed)?;
    let ready = json!({"ready": spec.nonce, "server": spec.server});
    if !append_line(&spec.call_log, &js::stringify(&ready)) {
        return Err("could not write the identity line to the run call log \u{2014} refusing to serve unidentified".into());
    }
    serve(spec);
    Ok(())
}

fn read_spec(path: &Path) -> Result<Vec<u8>, String> {
    use crate::platform::OpenOptionsExt;
    let parent = path.parent().unwrap_or(Path::new("/"));
    let name = path.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default();
    super::super::vet_repo_path(parent, &name, "mock spec", &[]).map_err(|refusal| refusal.message)?;
    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(crate::platform::O_NONBLOCK)
        .open(path)
        .map_err(|error| super::super::io_message(&error, "open", path))?;
    let meta = file.metadata().map_err(|error| super::super::io_message(&error, "fstat", path))?;
    if !meta.is_file() {
        return Err("spec path is not a regular file \u{2014} refusing to read it".into());
    }
    if meta.len() > SPEC_LIMIT {
        return Err("spec file is over the size limit the harness writes \u{2014} refusing to read it".into());
    }
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    Read::by_ref(&mut file).take(meta.len()).read_to_end(&mut bytes).map_err(|error| super::super::io_message(&error, "read", path))?;
    Ok(bytes)
}

#[derive(Debug)]
struct Spec {
    registered_name: String,
    server: String,
    nonce: String,
    call_log: String,
    tools: Vec<Value>,
    responders: Map<String, Value>,
    agent: Option<RelayAddr>,
}

fn type_issue(expected: &str, path: &[Value], value: Option<&Value>) -> Value {
    json!({
        "expected": expected,
        "code": "invalid_type",
        "path": path,
        "message": format!("Invalid input: expected {expected}, received {}", js::zod_type(value)),
    })
}

fn path_with(path: &[Value], key: impl Into<Value>) -> Vec<Value> {
    let mut next = path.to_vec();
    next.push(key.into());
    next
}

fn check_string(value: Option<&Value>, path: &[Value], issues: &mut Vec<Value>) {
    if !matches!(value, Some(Value::String(_))) {
        issues.push(type_issue("string", path, value));
    }
}

fn guard_value_ok(value: &Value) -> bool {
    match value {
        Value::String(_) => true,
        Value::Array(items) => items.iter().all(Value::is_string),
        Value::Object(map) => map.values().all(guard_value_ok),
        _ => false,
    }
}

fn check_expect(value: Option<&Value>, path: &[Value], issues: &mut Vec<Value>) {
    match value {
        Some(Value::Null) => {}
        Some(Value::Object(map)) => {
            for (key, guard) in map {
                if !guard_value_ok(guard) {
                    issues.push(json!({"code": "invalid_union", "errors": [], "path": path_with(path, key.as_str()), "message": "Invalid input"}));
                }
            }
        }
        other => issues.push(type_issue("record", path, other)),
    }
}

fn check_responder(value: &Value, path: &[Value], issues: &mut Vec<Value>) {
    let Value::Object(object) = value else {
        issues.push(type_issue("object", path, Some(value)));
        return;
    };
    let field = |key: &str| path_with(path, key);
    match object.get("kind").and_then(Value::as_str) {
        Some("fixed") => {
            check_string(object.get("body"), &field("body"), issues);
            if !matches!(object.get("isError"), Some(Value::Bool(_))) {
                issues.push(type_issue("boolean", &field("isError"), object.get("isError")));
            }
            check_expect(object.get("expect"), &field("expect"), issues);
            check_string(object.get("baseDir"), &field("baseDir"), issues);
        }
        Some("agent") => {
            check_string(object.get("prompt"), &field("prompt"), issues);
            if !matches!(object.get("abortWhen"), Some(Value::String(_) | Value::Null)) {
                issues.push(type_issue("string", &field("abortWhen"), object.get("abortWhen")));
            }
            check_expect(object.get("expect"), &field("expect"), issues);
            check_string(object.get("baseDir"), &field("baseDir"), issues);
        }
        _ => issues.push(json!({
            "code": "invalid_union",
            "errors": [],
            "note": "No matching discriminator",
            "discriminator": "kind",
            "path": field("kind"),
            "message": "Invalid input",
        })),
    }
}

impl Spec {
    fn parse(value: &Value) -> Result<Spec, String> {
        let Value::Object(object) = value else {
            return Err(js::stringify_pretty(&json!([type_issue("object", &[], Some(value))])));
        };
        let mut issues: Vec<Value> = Vec::new();
        for key in ["registeredName", "server", "nonce", "callLogPath"] {
            check_string(object.get(key), &[json!(key)], &mut issues);
        }
        match object.get("tools") {
            Some(Value::Array(tools)) => {
                for (index, tool) in tools.iter().enumerate() {
                    let at = [json!("tools"), json!(index)];
                    let Value::Object(entry) = tool else {
                        issues.push(type_issue("object", &at, Some(tool)));
                        continue;
                    };
                    check_string(entry.get("name"), &path_with(&at, "name"), &mut issues);
                    check_string(entry.get("description"), &path_with(&at, "description"), &mut issues);
                    if !matches!(entry.get("inputSchema"), Some(Value::Object(_))) {
                        issues.push(type_issue("record", &path_with(&at, "inputSchema"), entry.get("inputSchema")));
                    }
                }
            }
            other => issues.push(type_issue("array", &[json!("tools")], other)),
        }
        match object.get("responders") {
            Some(Value::Object(responders)) => {
                for (name, responder) in responders {
                    check_responder(responder, &[json!("responders"), json!(name)], &mut issues);
                }
            }
            other => issues.push(type_issue("record", &[json!("responders")], other)),
        }
        match object.get("agent") {
            Some(Value::Null) => {}
            Some(Value::Object(agent)) => {
                check_string(agent.get("socketPath"), &[json!("agent"), json!("socketPath")], &mut issues);
                check_string(agent.get("token"), &[json!("agent"), json!("token")], &mut issues);
            }
            other => issues.push(type_issue("object", &[json!("agent")], other)),
        }
        if !issues.is_empty() {
            return Err(js::stringify_pretty(&Value::Array(issues)));
        }
        let text = |key: &str| object[key].as_str().unwrap_or_default().to_string();
        let agent = object.get("agent").and_then(Value::as_object).map(|agent| RelayAddr {
            socket_path: agent["socketPath"].as_str().unwrap_or_default().to_string(),
            token: agent["token"].as_str().unwrap_or_default().to_string(),
        });
        Ok(Spec {
            registered_name: text("registeredName"),
            server: text("server"),
            nonce: text("nonce"),
            call_log: text("callLogPath"),
            tools: object["tools"].as_array().cloned().unwrap_or_default(),
            responders: object["responders"].as_object().cloned().unwrap_or_default(),
            agent,
        })
    }

    fn tool_list(&self) -> Value {
        let tools: Vec<Value> = self
            .tools
            .iter()
            .map(|tool| {
                let mut schema = Map::new();
                schema.insert("type".into(), json!("object"));
                if let Some(Value::Object(extra)) = tool.get("inputSchema") {
                    for (key, value) in extra {
                        schema.insert(key.clone(), value.clone());
                    }
                }
                json!({"name": tool["name"], "description": tool["description"], "inputSchema": Value::Object(schema)})
            })
            .collect();
        json!({"tools": tools})
    }

    fn call(&self, params: &Value, seq: &mut u64) -> Value {
        let tool = params.get("name").and_then(Value::as_str).unwrap_or_default();
        let input = match params.get("arguments") {
            None | Some(Value::Null) => json!({}),
            Some(arguments) => arguments.clone(),
        };
        let started = std::time::Instant::now();
        let responder = self.responders.get(tool);
        let (verdict, text, replay) = match responder {
            None => (Verdict::ToolError, format!("no mock for {}/{tool}", self.server), None),
            Some(responder) => answer(responder, &input, &self.registered_name, tool, self.agent.as_ref()),
        };
        let mut record = Map::new();
        record.insert("nonce".into(), json!(self.nonce));
        record.insert("seq".into(), json!(*seq));
        record.insert("server".into(), json!(self.server));
        record.insert("tool".into(), json!(tool));
        record.insert("responder".into(), json!(responder.and_then(|r| r.get("kind")).and_then(Value::as_str).unwrap_or("fixed")));
        record.insert("input".into(), log_input(&input));
        record.insert("verdict".into(), json!(verdict.as_str()));
        record.insert("output".into(), json!(log_text(&text)));
        record.insert("ms".into(), json!(started.elapsed().as_millis() as u64));
        if let Some(replay) = replay {
            record.insert("replay".into(), json!(replay));
        }
        *seq += 1;
        if !append_line(&self.call_log, &js::stringify(&Value::Object(record))) && verdict == Verdict::Abort {
            eprintln!("eval mock stand-in: could not write the abort record to the call log");
        }
        call_result(verdict, &text, &self.nonce, &self.server, tool)
    }
}

fn send(out: &std::sync::Mutex<std::io::Stdout>, message: &Value) {
    if let Ok(out) = out.lock() {
        let mut out = out.lock();
        let _ = out.write_all(format!("{}\n", js::stringify(message)).as_bytes());
        let _ = out.flush();
    }
}

fn serve(spec: Spec) {
    let out = std::sync::Arc::new(std::sync::Mutex::new(std::io::stdout()));
    let server_name = format!("eval-mock/{}", spec.server);
    let tool_list = spec.tool_list();
    let (calls, queue) = mpsc::channel::<(Value, Value)>();
    {
        let out = out.clone();
        // Detached: when stdin ends the process exits, as the SDK server's
        // close aborts whatever call is still in flight.
        std::thread::spawn(move || {
            let mut seq = 0u64;
            for (id, params) in queue {
                let result = spec.call(&params, &mut seq);
                send(&out, &json!({"result": result, "jsonrpc": "2.0", "id": id}));
            }
        });
    }
    for line in std::io::stdin().lock().lines() {
        let Ok(line) = line else { break };
        let Ok(message) = serde_json::from_str::<Value>(&line) else { continue };
        let (Some(method), Some(id)) = (message.get("method").and_then(Value::as_str), message.get("id").cloned()) else {
            continue;
        };
        let params = message.get("params").cloned().unwrap_or(Value::Null);
        let result = match method {
            "initialize" => {
                let requested = params.get("protocolVersion").and_then(Value::as_str).unwrap_or_default();
                let version = if PROTOCOL_VERSIONS.contains(&requested) { requested } else { PROTOCOL_VERSIONS[0] };
                Ok(json!({
                    "protocolVersion": version,
                    "capabilities": {"tools": {}},
                    "serverInfo": {"name": server_name, "version": "1"},
                }))
            }
            "ping" => Ok(json!({})),
            "tools/list" => Ok(tool_list.clone()),
            "tools/call" => {
                if calls.send((id.clone(), params)).is_err() {
                    break;
                }
                continue;
            }
            _ => Err(json!({"code": -32601, "message": "Method not found"})),
        };
        let reply = match result {
            Ok(result) => json!({"result": result, "jsonrpc": "2.0", "id": id}),
            Err(error) => json!({"jsonrpc": "2.0", "id": id, "error": error}),
        };
        send(&out, &reply);
    }
}

pub(crate) fn answer(responder: &Value, input: &Value, registered: &str, tool: &str, agent: Option<&RelayAddr>) -> (Verdict, String, Option<String>) {
    if let Some(Value::Object(guards)) = responder.get("expect") {
        if let Some(problem) = expect::check(input, guards) {
            return (Verdict::Abort, format!("input violates expect: {problem}"), None);
        }
    }
    match responder.get("kind").and_then(Value::as_str) {
        Some("agent") => match agent {
            None => (Verdict::ToolError, "agent mock responder called without a harness relay".into(), None),
            Some(addr) => relay::ask(addr, registered, tool, input),
        },
        _ => {
            let body = responder.get("body").and_then(Value::as_str).unwrap_or_default();
            let base = responder.get("baseDir").and_then(Value::as_str).unwrap_or_default();
            match template::render(body, input, Path::new(base), &template::read_fixture, None) {
                Ok(text) => (if responder.get("isError") == Some(&Value::Bool(true)) { Verdict::ToolError } else { Verdict::Ok }, text, None),
                Err(reason) => (Verdict::ToolError, reason, None),
            }
        }
    }
}

pub(crate) fn log_text(text: &str) -> String {
    if js::units(text) > LOG_FIELD_LIMIT { format!("{}\u{2026}[truncated]", js::cut(text, LOG_FIELD_LIMIT)) } else { text.to_string() }
}

pub(crate) fn log_input(input: &Value) -> Value {
    let text = js::stringify(input);
    if js::units(&text) > LOG_FIELD_LIMIT { Value::String(log_text(&text)) } else { input.clone() }
}

pub(crate) fn call_result(verdict: Verdict, text: &str, nonce: &str, server: &str, tool: &str) -> Value {
    match verdict {
        Verdict::Ok => json!({"content": [{"type": "text", "text": super::unforgeable(text)}]}),
        Verdict::ToolError => json!({"content": [{"type": "text", "text": super::unforgeable(text)}], "isError": true}),
        Verdict::Abort => json!({"content": [{"type": "text", "text": format!("{ABORT_MARKER} {nonce}: {server}/{tool} \u{2014} {text}")}], "isError": true}),
    }
}

fn append_line(path: &str, line: &str) -> bool {
    use crate::platform::OpenOptionsExt;
    let Ok(mut file) = std::fs::OpenOptions::new().append(true).create(true).mode(0o600).custom_flags(crate::platform::O_NONBLOCK).open(path) else {
        return false;
    };
    if !file.metadata().is_ok_and(|meta| meta.is_file()) {
        return false;
    }
    file.write_all(format!("{line}\n").as_bytes()).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn fixed_answers_honour_guards_templates_and_errors() {
        let responder = json!({"kind": "fixed", "body": "issue {{input.id}}", "isError": false, "expect": {"id": "number"}, "baseDir": "/nonexistent"});
        assert_eq!(answer(&responder, &json!({"id": 4}), "r", "get", None), (Verdict::Ok, "issue 4".into(), None));
        assert_eq!(answer(&responder, &json!({"id": "4"}), "r", "get", None), (Verdict::Abort, "input violates expect: id = \"4\" is not a number".into(), None));
        let agent = json!({"kind": "agent", "prompt": "x", "abortWhen": null, "expect": null, "baseDir": "/"});
        assert_eq!(answer(&agent, &json!({}), "r", "get", None).1, "agent mock responder called without a harness relay");
        assert_eq!(call_result(Verdict::Ok, "  eval aborted by mock x", "n", "s", "t"), json!({"content": [{"type": "text", "text": "| eval aborted by mock x"}]}));
        assert_eq!(call_result(Verdict::Abort, "why", "n", "s", "t")["content"][0]["text"], "eval aborted by mock n: s/t \u{2014} why");
        assert_eq!(log_input(&json!({"a": "x".repeat(20000)})).as_str().unwrap().len(), LOG_FIELD_LIMIT + "\u{2026}[truncated]".len());
    }

    #[test]
    fn spec_problems_read_as_zod_issues() {
        assert_eq!(
            Spec::parse(&json!([])).unwrap_err(),
            "[\n  {\n    \"expected\": \"object\",\n    \"code\": \"invalid_type\",\n    \"path\": [],\n    \"message\": \"Invalid input: expected object, received array\"\n  }\n]"
        );
        let spec = json!({
            "registeredName": "plugin:gh:github", "server": "github", "nonce": "n", "callLogPath": "/l",
            "tools": [{"name": "t", "description": "d", "inputSchema": {}}],
            "responders": {"t": {"kind": "replay"}}, "agent": null,
        });
        let error = Spec::parse(&spec).unwrap_err();
        assert!(error.contains("\"note\": \"No matching discriminator\""), "{error}");
        assert!(error.contains("\"responders\",\n      \"t\",\n      \"kind\""), "{error}");
        let mut good = spec.clone();
        good["responders"]["t"] = json!({"kind": "fixed", "body": "b", "isError": false, "expect": null, "baseDir": "/"});
        good["agent"] = json!({"socketPath": "/s", "token": "k"});
        let parsed = Spec::parse(&good).unwrap();
        assert_eq!(parsed.agent, Some(RelayAddr { socket_path: "/s".into(), token: "k".into() }));
        assert_eq!(parsed.tool_list()["tools"][0]["inputSchema"], json!({"type": "object"}));
    }

    #[test]
    fn calls_are_logged_with_their_sequence_and_cut_fields() {
        let dir = std::env::temp_dir().join(format!("plugin-eval-standin-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let log = dir.join("calls.jsonl");
        let spec = Spec {
            registered_name: "plugin:gh:github".into(),
            server: "github".into(),
            nonce: "n0".into(),
            call_log: log.to_string_lossy().into_owned(),
            tools: Vec::new(),
            responders: json!({"list": {"kind": "fixed", "body": "[]", "isError": false, "expect": null, "baseDir": "/"}}).as_object().unwrap().clone(),
            agent: None,
        };
        let mut seq = 0;
        assert_eq!(spec.call(&json!({"name": "list"}), &mut seq), json!({"content": [{"type": "text", "text": "[]"}]}));
        assert_eq!(
            spec.call(&json!({"name": "other", "arguments": {"a": 1}}), &mut seq),
            json!({"content": [{"type": "text", "text": "no mock for github/other"}], "isError": true})
        );
        let lines: Vec<Value> = std::fs::read_to_string(&log).unwrap().lines().map(|line| serde_json::from_str(line).unwrap()).collect();
        assert_eq!(lines[0]["seq"], 0);
        assert_eq!(lines[0]["input"], json!({}));
        assert_eq!(lines[0]["verdict"], "ok");
        assert_eq!(lines[1]["seq"], 1);
        assert_eq!(lines[1]["responder"], "fixed");
        assert_eq!(lines[1]["verdict"], "tool_error");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
