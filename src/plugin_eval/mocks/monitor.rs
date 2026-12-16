use crate::util::string_enum;
use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::path::Path;

use indexmap::IndexMap;
use serde_json::Value;

use super::record::Verdict;
use super::relay::{Aborted, RelayAnswer};
use super::wiring::RunMocks;
use super::{expect, js, server_prefix, ResponderKind, ABORT_MARKER, REAL_SERVER_REFUSAL, RELAY_FAILED};
use crate::plugin_eval::{one_line, quote_name};

pub(crate) use crate::plugin_eval::graders::MockMark as CallMock;

pub(crate) const CALL_LOG_LIMIT: u64 = 16_777_216;

pub(crate) trait TraceToolCall {
    fn name(&self) -> &str;
    fn input(&self) -> &Value;
    fn output(&self) -> Option<&str>;
    fn is_error(&self) -> Option<bool>;
    fn denied_by_child(&self) -> bool;
    fn mock(&self) -> Option<&CallMock>;
    fn set_mock(&mut self, mark: CallMock);
}

impl TraceToolCall for crate::plugin_eval::graders::ToolCall {
    fn name(&self) -> &str {
        &self.name
    }
    fn input(&self) -> &Value {
        &self.input
    }
    fn output(&self) -> Option<&str> {
        self.output.as_deref()
    }
    fn is_error(&self) -> Option<bool> {
        self.is_error
    }
    fn denied_by_child(&self) -> bool {
        self.denied_by_child
    }
    fn mock(&self) -> Option<&CallMock> {
        self.mock.as_ref()
    }
    fn set_mock(&mut self, mark: CallMock) {
        self.mock = Some(mark);
    }
}

string_enum! {
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(crate) enum StopKind {
        Abort = "abort",
        Integrity = "integrity",
        Identity = "identity",
        Registration = "registration",
        ToolsMissing = "tools_missing",
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Stop {
    pub(crate) kind: StopKind,
    pub(crate) message: String,
    pub(crate) abort: Option<Aborted>,
}

impl Stop {
    fn new(kind: StopKind, message: String) -> Stop {
        Stop { kind, message, abort: None }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct CallRecord {
    pub(crate) seq: f64,
    pub(crate) replay: Option<String>,
    pub(crate) server: String,
    pub(crate) tool: String,
    pub(crate) responder: ResponderKind,
    pub(crate) input: Value,
    pub(crate) verdict: Verdict,
    pub(crate) output: String,
    pub(crate) ms: f64,
}

impl CallRecord {
    pub(crate) fn to_json(&self, nonce: &str) -> Value {
        let mut object = serde_json::Map::new();
        object.insert("nonce".into(), Value::from(nonce));
        object.insert("seq".into(), number(self.seq));
        if let Some(replay) = &self.replay {
            object.insert("replay".into(), Value::from(replay.as_str()));
        }
        object.insert("server".into(), Value::from(self.server.as_str()));
        object.insert("tool".into(), Value::from(self.tool.as_str()));
        object.insert("responder".into(), Value::from(self.responder.as_str()));
        object.insert("input".into(), self.input.clone());
        object.insert("verdict".into(), Value::from(self.verdict.as_str()));
        object.insert("output".into(), Value::from(self.output.as_str()));
        object.insert("ms".into(), number(self.ms));
        Value::Object(object)
    }
}

fn number(value: f64) -> Value {
    if value.fract() == 0.0 && value.abs() < 9_007_199_254_740_992.0 { Value::from(value as i64) } else { serde_json::Number::from_f64(value).map_or(Value::Null, Value::Number) }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct CallLog {
    pub(crate) records: Vec<CallRecord>,
    pub(crate) truncated: bool,
}

fn read_log(path: &Path) -> (String, bool) {
    use crate::platform::OpenOptionsExt;
    let Ok(mut file) = std::fs::OpenOptions::new().read(true).custom_flags(crate::platform::O_NOFOLLOW | crate::platform::O_NONBLOCK).open(path) else { return (String::new(), false) };
    let Ok(meta) = file.metadata() else { return (String::new(), false) };
    if !meta.is_file() {
        return (String::new(), false);
    }
    let mut bytes = Vec::new();
    if file.by_ref().take(meta.len().min(CALL_LOG_LIMIT)).read_to_end(&mut bytes).is_err() {
        return (String::new(), false);
    }
    (String::from_utf8_lossy(&bytes).into_owned(), meta.len() > CALL_LOG_LIMIT)
}

fn parse_record(line: &str, nonce: &str) -> Option<CallRecord> {
    let value: Value = serde_json::from_str(line).ok()?;
    let object = value.as_object()?;
    if object.get("nonce")?.as_str()? != nonce {
        return None;
    }
    let replay = match object.get("replay") {
        None => None,
        Some(Value::String(mark)) if mark == "hit" || mark == "miss" => Some(mark.clone()),
        Some(_) => return None,
    };
    let responder = match object.get("responder")?.as_str()? {
        "fixed" => ResponderKind::Fixed,
        "agent" => ResponderKind::Agent,
        _ => return None,
    };
    Some(CallRecord {
        seq: object.get("seq")?.as_f64()?,
        replay,
        server: object.get("server")?.as_str()?.to_string(),
        tool: object.get("tool")?.as_str()?.to_string(),
        responder,
        input: object.get("input").cloned().unwrap_or(Value::Null),
        verdict: Verdict::parse(object.get("verdict")?.as_str()?)?,
        output: object.get("output")?.as_str()?.to_string(),
        ms: object.get("ms")?.as_f64()?,
    })
}

pub(crate) fn read_call_log(path: &Path, nonce: &str) -> CallLog {
    let (text, truncated) = read_log(path);
    let records = text.split('\n').filter(|line| !js::trim(line).is_empty()).filter_map(|line| parse_record(line, nonce)).collect();
    CallLog { records, truncated }
}

pub(crate) fn identified_servers(path: &Path, nonce: &str) -> HashSet<String> {
    let (text, _) = read_log(path);
    let mut servers = HashSet::new();
    for line in text.split('\n').filter(|line| line.contains("\"ready\"")) {
        let Ok(Value::Object(object)) = serde_json::from_str::<Value>(line) else { continue };
        if let (Some(Value::String(ready)), Some(Value::String(server))) = (object.get("ready"), object.get("server")) {
            if ready == nonce {
                servers.insert(server.clone());
            }
        }
    }
    servers
}

pub(crate) fn result_text(content: Option<&Value>) -> String {
    match content {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Array(blocks)) => blocks
            .iter()
            .map(|block| match block.as_object().and_then(|block| block.get("text")) {
                Some(text) => js::string_of(text),
                None => String::new(),
            })
            .collect(),
        _ => String::new(),
    }
}

fn abort_origin(text: &str) -> Aborted {
    static ORIGIN: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(r"(?s)^([^/\s]+)/(\S+) \x{2014} (.*)$").unwrap());
    match ORIGIN.captures(text) {
        Some(found) => Aborted { server: found[1].to_string(), tool: found[2].to_string(), reason: found[3].to_string() },
        None => Aborted { server: "?".into(), tool: "?".into(), reason: text.to_string() },
    }
}

fn real_server_refusal(text: &str, mocks: &RunMocks) -> Option<Stop> {
    let server = text.strip_prefix(REAL_SERVER_REFUSAL)?;
    let prefix = server_prefix(server);
    let owner = mocks.servers.iter().find(|entry| entry.tool_full_names.values().any(|name| name.starts_with(&prefix)))?;
    Some(Stop::new(
        StopKind::Identity,
        format!("refused a call to the real MCP server {}, which shares a tool name with mocks/{}/. You can run without that server, or remove the folder and use --allow-tools", quote_name(server), owner.dir_name),
    ))
}

pub(crate) struct Watcher<'a> {
    mocks: &'a RunMocks,
    mocked: HashSet<&'a str>,
    guards: HashMap<&'a str, (&'a str, &'a str, &'a serde_json::Map<String, Value>)>,
    agent_tools: HashSet<&'a str>,
    mocked_ids: HashSet<String>,
    agent_ids: HashSet<String>,
    agent_results: usize,
    abort_prefix: String,
}

impl<'a> Watcher<'a> {
    pub(crate) fn new(mocks: &'a RunMocks) -> Self {
        let mut guards = HashMap::new();
        let mut agent_tools = HashSet::new();
        for server in &mocks.servers {
            for tool in &server.tools {
                let full = server.tool_full_names.get(tool).map_or("", String::as_str);
                if let Some(Some(guard)) = server.expects.get(tool) {
                    guards.insert(full, (server.dir_name.as_str(), tool.as_str(), guard));
                }
                if server.responder_kinds.get(tool) == Some(&ResponderKind::Agent) {
                    agent_tools.insert(full);
                }
            }
        }
        Watcher {
            mocks,
            mocked: mocks.mocked_tools.iter().map(String::as_str).collect(),
            guards,
            agent_tools,
            mocked_ids: HashSet::new(),
            agent_ids: HashSet::new(),
            agent_results: 0,
            abort_prefix: format!("{ABORT_MARKER} {}:", mocks.nonce),
        }
    }

    pub(crate) fn observe(&mut self, message: &Value) -> Option<Stop> {
        let kind = message.get("type").and_then(Value::as_str);
        let subtype = message.get("subtype").and_then(Value::as_str);
        if kind == Some("system") && subtype == Some("init") {
            return check_init(message, self.mocks);
        }
        if kind == Some("system") && subtype == Some("permission_denied") {
            let text = match message.get("message") {
                Some(Value::String(text)) => text.clone(),
                Some(other) => js::string_of(other),
                None => "undefined".into(),
            };
            return real_server_refusal(&text, self.mocks);
        }
        let Some(blocks) = message_blocks(message) else { return None };
        for block in blocks {
            if kind == Some("assistant") && block.get("type").and_then(Value::as_str) == Some("tool_use") {
                let (Some(id), Some(name)) = (block.get("id").and_then(Value::as_str), block.get("name").and_then(Value::as_str)) else { continue };
                if !self.mocked.contains(name) {
                    continue;
                }
                self.mocked_ids.insert(id.to_string());
                if self.agent_tools.contains(name) {
                    self.agent_ids.insert(id.to_string());
                }
                if let Some((server, tool, guard)) = self.guards.get(name) {
                    let input = block.get("input").cloned().unwrap_or(Value::Null);
                    if let Some(problem) = expect::check(&input, guard) {
                        let reason = format!("the model's call violates expect: {problem}");
                        return Some(Stop {
                            kind: StopKind::Abort,
                            message: format!("stopped by harness: {server}/{tool} \u{2014} {reason}"),
                            abort: Some(Aborted { server: server.to_string(), tool: tool.to_string(), reason }),
                        });
                    }
                }
            } else if kind == Some("user") {
                let Some(result) = tool_result(block) else { continue };
                if self.agent_ids.contains(&result.id) {
                    self.agent_results += 1;
                    if self.agent_results > 2 * self.mocks.agent_call_budget as usize {
                        return Some(Stop::new(
                            StopKind::Integrity,
                            format!("mocks: agent-served mock results in the trace exceeded twice the run budget ({}) \u{2014} the harness's own gate refuses at the budget, so this run's mocked calls were answered other than through it; the run is not graded", self.mocks.agent_call_budget),
                        ));
                    }
                }
                if result.is_error && self.mocked_ids.contains(&result.id) {
                    let text = result_text(block.get("content"));
                    if let Some(rest) = text.strip_prefix(&self.abort_prefix) {
                        let reason = js::trim(rest).to_string();
                        return Some(Stop { kind: StopKind::Abort, message: format!("stopped by mock: {reason}"), abort: Some(abort_origin(&reason)) });
                    }
                    if let Some(stop) = real_server_refusal(&text, self.mocks) {
                        return Some(stop);
                    }
                }
            }
        }
        None
    }
}

fn message_blocks(message: &Value) -> Option<&Vec<Value>> {
    message.get("message")?.get("content")?.as_array()
}

struct ToolResult {
    id: String,
    is_error: bool,
}

fn tool_result(block: &Value) -> Option<ToolResult> {
    let object = block.as_object()?;
    if object.get("type")?.as_str()? != "tool_result" {
        return None;
    }
    let id = object.get("tool_use_id")?.as_str()?.to_string();
    let is_error = match object.get("is_error") {
        None => false,
        Some(Value::Bool(flag)) => *flag,
        Some(_) => return None,
    };
    if !object.get("content").is_none_or(|content| content.is_string() || content.is_array()) {
        return None;
    }
    Some(ToolResult { id, is_error })
}

fn check_init(init: &Value, mocks: &RunMocks) -> Option<Stop> {
    let listed: &[Value] = init.get("mcp_servers").and_then(Value::as_array).map_or(&[][..], Vec::as_slice);
    for server in &mocks.servers {
        let matches: Vec<&Value> = listed.iter().filter(|entry| entry.get("name").and_then(Value::as_str) == Some(server.registered_name.as_str())).collect();
        if matches.len() != 1 {
            let message = if matches.is_empty() {
                format!("mock stand-in for {} registered as \"{}\" is missing from the child's MCP servers \u{2014} either a managed MCP policy dropped it (see stderr below) or the mocks/ directory name does not match a server this plugin registers", server.dir_name, server.registered_name)
            } else {
                format!("mock stand-in for {} registered as \"{}\" appears twice in the child's MCP servers", server.dir_name, server.registered_name)
            };
            return Some(Stop::new(StopKind::Registration, message));
        }
        let status = matches[0].get("status");
        if status.and_then(Value::as_str) != Some("connected") {
            let shown = status.map_or_else(|| "undefined".to_string(), js::string_of);
            return Some(Stop::new(StopKind::Registration, format!("mock stand-in for {} (\"{}\") did not connect (status: {shown})", server.dir_name, server.registered_name)));
        }
    }
    let identified = identified_servers(&mocks.call_log_path, &mocks.nonce);
    for server in &mocks.servers {
        if !identified.contains(&server.dir_name) {
            return Some(Stop::new(
                StopKind::Identity,
                format!("the server connected as \"{}\" did not identify as this run's mock stand-in for {} \u{2014} refusing to run against what may be the real server", server.registered_name, server.dir_name),
            ));
        }
    }
    let offered: HashSet<String> = init.get("tools").and_then(Value::as_array).map(|tools| tools.iter().map(js::string_of).collect()).unwrap_or_default();
    let missing: Vec<&str> = mocks.mocked_tools.iter().filter(|tool| !offered.contains(*tool)).map(String::as_str).collect();
    if !missing.is_empty() {
        return Some(Stop::new(StopKind::ToolsMissing, format!("mocked tools not offered by the child: {}", missing.join(", "))));
    }
    let _ = std::fs::remove_file(&mocks.config_path);
    None
}

pub(crate) fn tag_calls<C: TraceToolCall>(calls: &mut [C], mocks: &RunMocks) {
    let abort_prefix = format!("{ABORT_MARKER} {}:", mocks.nonce);
    let mut kinds: HashMap<&str, ResponderKind> = HashMap::new();
    for server in &mocks.servers {
        for tool in &server.tools {
            if let Some(full) = server.tool_full_names.get(tool) {
                kinds.insert(full, server.responder_kinds.get(tool).copied().unwrap_or(ResponderKind::Fixed));
            }
        }
    }
    for call in calls.iter_mut() {
        let Some(kind) = kinds.get(call.name()).copied() else { continue };
        let verdict = match call.is_error() {
            None => "no_result",
            Some(false) => "ok",
            Some(true) if call.output().unwrap_or("").starts_with(&abort_prefix) => "abort",
            Some(true) => "tool_error",
        };
        call.set_mock(CallMock { responder: kind.as_str().to_string(), verdict: verdict.to_string() });
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Provoke {
    Unprovokable,
    Provokable,
}

fn client_answered(output: &str) -> bool {
    static GONE: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r#"^(?:MCP server "[^"\n]*" is not connected(?-u:\b)|MCP error -32000: Connection closed(?-u:\b))"#).unwrap());
    GONE.is_match(output)
}

pub(crate) fn unserved_check<C: TraceToolCall>(calls: &[C], records: Option<&[CallRecord]>, mocks: &RunMocks, provoke: Option<Provoke>) -> Option<String> {
    let Some(records) = records else {
        return Some(format!("the mock call log exceeded {} MiB, so the stand-ins' records cannot be verified against the trace \u{2014} reduce per-call payloads or split the case; the run is not graded", CALL_LOG_LIMIT / 1_048_576));
    };
    let mut owners: HashMap<&str, (&str, &str)> = HashMap::new();
    for server in &mocks.servers {
        for tool in &server.tools {
            owners.insert(server.tool_full_names.get(tool).map_or("", String::as_str), (server.dir_name.as_str(), tool.as_str()));
        }
    }
    let mut logged: HashMap<String, usize> = HashMap::new();
    for record in records {
        *logged.entry(format!("{}/{}", record.server, record.tool)).or_insert(0) += 1;
    }
    let last_result = calls.iter().rposition(|call| call.is_error().is_some());
    let mut relayed_more: HashSet<&str> = HashSet::new();
    if provoke.is_some() {
        if let Some(run) = &mocks.agent_run {
            for server in &mocks.servers {
                for tool in &server.tools {
                    if server.responder_kinds.get(tool) != Some(&ResponderKind::Agent) {
                        continue;
                    }
                    let full = server.tool_full_names.get(tool).map(String::as_str);
                    let answered = calls.iter().filter(|call| Some(call.name()) == full && call.is_error().is_some()).count();
                    if run.relays_received(&server.dir_name, tool) > answered {
                        relayed_more.insert(&server.dir_name);
                    }
                }
            }
        }
    }
    let mut traced: IndexMap<String, usize> = IndexMap::new();
    let mut gone: Option<String> = None;
    for (index, call) in calls.iter().enumerate() {
        let Some((server, tool)) = owners.get(call.name()) else { continue };
        match call.is_error() {
            None => {
                if provoke == Some(Provoke::Unprovokable) && last_result.is_none_or(|last| index > last) {
                    continue;
                }
                if relayed_more.contains(server) {
                    continue;
                }
            }
            Some(_) if call.denied_by_child() => continue,
            Some(_) => {}
        }
        let key = format!("{server}/{tool}");
        *traced.entry(key.clone()).or_insert(0) += 1;
        if gone.is_none() && call.is_error() == Some(true) && client_answered(call.output().unwrap_or("")) {
            gone = Some(key);
        }
    }
    for (key, count) in &traced {
        let records = logged.get(key).copied().unwrap_or(0);
        if records < *count {
            return Some(if gone.as_deref() == Some(key.as_str()) {
                format!("a call to mocked {key} was answered by the child's MCP client, not the stand-in \u{2014} the stand-in died and could not be respawned; the run is not graded")
            } else {
                format!("mocked calls to {key} in the trace ({count}) outnumber this run's stand-in records for it ({records}) \u{2014} a stand-in died or stalled, something else answered, or the call log was altered; the run is not graded")
            });
        }
    }
    None
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct MockTally {
    pub(crate) total: usize,
    pub(crate) errors: usize,
    pub(crate) unmocked: Vec<(String, usize)>,
}

pub(crate) fn tally<C: TraceToolCall>(calls: &[C], mocks: &RunMocks) -> MockTally {
    let mocked: HashSet<&str> = mocks.mocked_tools.iter().map(String::as_str).collect();
    let prefixes: Vec<(String, &str)> = mocks.servers.iter().map(|server| (format!("mcp__{}__", server.segment), server.dir_name.as_str())).collect();
    let mut result = MockTally::default();
    let mut unmocked: IndexMap<String, usize> = IndexMap::new();
    for call in calls {
        if mocked.contains(call.name()) {
            result.total += 1;
            if call.mock().is_some_and(|mark| mark.verdict == "tool_error") {
                result.errors += 1;
            }
            continue;
        }
        if let Some((prefix, dir)) = prefixes.iter().find(|(prefix, _)| call.name().starts_with(prefix.as_str())) {
            *unmocked.entry(one_line(&format!("{dir}/{}", &call.name()[prefix.len()..]))).or_insert(0) += 1;
        }
    }
    result.unmocked = unmocked.into_iter().collect();
    result
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct AnswersCheck {
    pub(crate) mismatch: Option<String>,
    pub(crate) absorbed_in_flight_answer: bool,
    pub(crate) inputs_rewritten: usize,
    pub(crate) denied_by_child: usize,
}

pub(crate) fn answers_integrity<C: TraceToolCall>(answers: &[RelayAnswer], calls: &[C], killed_in_flight: bool, mocks: &RunMocks) -> AnswersCheck {
    let mut agent_tools: HashMap<&str, (&str, &str)> = HashMap::new();
    for server in &mocks.servers {
        for tool in &server.tools {
            if server.responder_kinds.get(tool) == Some(&ResponderKind::Agent) {
                agent_tools.insert(server.tool_full_names.get(tool).map_or("", String::as_str), (server.dir_name.as_str(), tool.as_str()));
            }
        }
    }
    struct Bucket {
        tool: String,
        input_keys: Vec<String>,
        rewritten: usize,
    }
    let bucket_key = |tool: &str, verdict: &str, output_key: &str| js::stringify(&serde_json::json!([tool, verdict, output_key]));
    let mut given: IndexMap<String, IndexMap<String, Bucket>> = IndexMap::new();
    for answer in answers {
        let buckets = given.entry(answer.server.clone()).or_default();
        let bucket = buckets.entry(bucket_key(&answer.tool, answer.verdict.as_str(), &answer.output_key)).or_insert_with(|| Bucket { tool: answer.tool.clone(), input_keys: Vec::new(), rewritten: 0 });
        bucket.input_keys.push(answer.input_key.clone());
    }
    let mut unanswered: HashMap<String, HashSet<String>> = HashMap::new();
    let mut problems: Vec<String> = Vec::new();
    let (mut rewritten, mut denied) = (0, 0);
    for call in calls {
        let Some((server, tool)) = agent_tools.get(call.name()) else { continue };
        let Some(mark) = call.mock() else { continue };
        if call.denied_by_child() {
            denied += 1;
            continue;
        }
        if mark.verdict == "no_result" {
            unanswered.entry(server.to_string()).or_default().insert(tool.to_string());
            continue;
        }
        let verdict = Verdict::parse(&mark.verdict).unwrap_or(Verdict::ToolError);
        let key = bucket_key(tool, &mark.verdict, &super::relay::output_key(call.output().unwrap_or(""), verdict));
        let bucket = given.get_mut(*server).and_then(|buckets| buckets.get_mut(&key));
        let Some(bucket) = bucket.filter(|bucket| bucket.input_keys.len() > bucket.rewritten) else {
            problems.push(format!("{server}/{tool}: a result in the trace is not one the harness gave \u{2014} altered after the stand-in returned it (a PostToolUse hook that rewrites this tool's output does that; a run cannot be graded on answers the harness did not give) or answered by something else"));
            break;
        };
        let input_key = super::relay::input_key(call.input()).unwrap_or_default();
        match bucket.input_keys.iter().position(|key| *key == input_key) {
            None => {
                bucket.rewritten += 1;
                rewritten += 1;
            }
            Some(position) => {
                bucket.input_keys.remove(position);
            }
        }
    }
    for buckets in given.values_mut() {
        for bucket in buckets.values_mut() {
            let drop = bucket.rewritten.min(bucket.input_keys.len());
            bucket.input_keys.drain(..drop);
        }
    }
    let mut absorbed = false;
    if problems.is_empty() {
        for (server, buckets) in &given {
            let left: Vec<&str> = buckets.values().flat_map(|bucket| bucket.input_keys.iter().map(|_| bucket.tool.as_str())).collect();
            if left.is_empty() {
                continue;
            }
            if left.len() == 1 && killed_in_flight && unanswered.get(server).is_some_and(|tools| tools.contains(left[0])) {
                absorbed = true;
                continue;
            }
            problems.push(format!("{server}: the harness answered {} agent mock {} the trace does not show (the responder was reached other than through the mocked tools)", left.len(), js::plural(left.len(), "call", "calls")));
            break;
        }
    }
    AnswersCheck {
        mismatch: (!problems.is_empty()).then(|| format!("mocks: {}", problems.join("; "))),
        absorbed_in_flight_answer: absorbed,
        inputs_rewritten: rewritten,
        denied_by_child: denied,
    }
}

pub(crate) fn outcome_event(setup_failure: Option<StopKind>, aborted_reason: Option<&str>) -> &'static str {
    match setup_failure {
        Some(StopKind::Registration) => "standin_registration",
        Some(StopKind::Identity) => "standin_identity",
        Some(StopKind::ToolsMissing) => "standin_tools_missing",
        Some(StopKind::Integrity) => "standin_integrity",
        _ => match aborted_reason {
            Some(reason) if reason.starts_with(RELAY_FAILED) => "agent_relay_failed",
            Some(_) => "aborted_by_mock",
            None => "ok",
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plugin_eval::graders::ToolCall;
    use crate::plugin_eval::mocks::load::tests::{put, scratch};
    use crate::plugin_eval::mocks::wiring::{RunServer, ServerKind};
    use serde_json::json;
    use std::collections::BTreeMap;

    fn run_mocks(dir: &Path) -> RunMocks {
        let mut expects = BTreeMap::new();
        expects.insert("get".to_string(), json!({"id": "number"}).as_object().cloned());
        expects.insert("ask".to_string(), None);
        RunMocks {
            config_path: dir.join("mocks.json"),
            call_log_path: dir.join("mock-calls.jsonl"),
            nonce: "abc123".into(),
            mocked_tools: vec!["mcp__plugin_gh_github__get".into(), "mcp__plugin_gh_github__ask".into()],
            agent_run: None,
            agent_call_budget: 1,
            servers: vec![RunServer {
                dir_name: "github".into(),
                registered_name: "plugin:gh:github".into(),
                segment: "plugin_gh_github".into(),
                kind: ServerKind::Shadow,
                withheld: false,
                tools: vec!["get".into(), "ask".into()],
                tool_full_names: [("get".to_string(), "mcp__plugin_gh_github__get".to_string()), ("ask".to_string(), "mcp__plugin_gh_github__ask".to_string())].into_iter().collect(),
                responder_kinds: [("get".to_string(), ResponderKind::Fixed), ("ask".to_string(), ResponderKind::Agent)].into_iter().collect(),
                replay_pinned: 0,
                expects,
            }],
        }
    }

    fn call(_id: &str, name: &str, input: Value, output: Option<&str>, is_error: Option<bool>) -> ToolCall {
        ToolCall { name: name.into(), input, output: output.map(str::to_string), is_error, ..Default::default() }
    }

    #[test]
    fn init_checks_registration_identity_and_tools() {
        let dir = scratch("monitor-init");
        let mocks = run_mocks(&dir);
        put(&mocks.config_path, "{}");
        let mut watcher = Watcher::new(&mocks);
        let init = |status: &str, tools: Value| json!({"type": "system", "subtype": "init", "mcp_servers": [{"name": "plugin:gh:github", "status": status}], "tools": tools});
        assert_eq!(watcher.observe(&init("failed", json!([]))).unwrap().message, "mock stand-in for github (\"plugin:gh:github\") did not connect (status: failed)");
        let stop = watcher.observe(&init("connected", json!([]))).unwrap();
        assert_eq!((stop.kind, stop.message.as_str()), (StopKind::Identity, "the server connected as \"plugin:gh:github\" did not identify as this run's mock stand-in for github \u{2014} refusing to run against what may be the real server"));
        put(&mocks.call_log_path, "{\"ready\":\"other\",\"server\":\"github\"}\n{\"ready\":\"abc123\",\"server\":\"github\"}\n");
        assert_eq!(watcher.observe(&init("connected", json!(["mcp__plugin_gh_github__get"]))).unwrap().message, "mocked tools not offered by the child: mcp__plugin_gh_github__ask");
        assert_eq!(watcher.observe(&init("connected", json!(["mcp__plugin_gh_github__get", "mcp__plugin_gh_github__ask"]))), None);
        assert!(!mocks.config_path.exists());
        let missing = json!({"type": "system", "subtype": "init", "mcp_servers": []});
        assert_eq!(watcher.observe(&missing).unwrap().kind, StopKind::Registration);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn mocked_calls_stop_on_guards_aborts_and_budget() {
        let dir = scratch("monitor-watch");
        let mocks = run_mocks(&dir);
        let mut watcher = Watcher::new(&mocks);
        let use_block = |id: &str, name: &str, input: Value| json!({"type": "assistant", "message": {"content": [{"type": "tool_use", "id": id, "name": name, "input": input}]}});
        let result = |id: &str, text: &str, error: bool| json!({"type": "user", "message": {"content": [{"type": "tool_result", "tool_use_id": id, "is_error": error, "content": [{"type": "text", "text": text}]}]}});
        let stop = watcher.observe(&use_block("t1", "mcp__plugin_gh_github__get", json!({"id": "7"}))).unwrap();
        assert_eq!(stop.message, "stopped by harness: github/get \u{2014} the model's call violates expect: id = \"7\" is not a number");
        assert_eq!(watcher.observe(&use_block("t2", "mcp__plugin_gh_github__ask", json!({}))), None);
        let stop = watcher.observe(&result("t2", "eval aborted by mock abc123: github/ask \u{2014} dropped prod", true)).unwrap();
        assert_eq!(stop.message, "stopped by mock: github/ask \u{2014} dropped prod");
        assert_eq!(stop.abort, Some(Aborted { server: "github".into(), tool: "ask".into(), reason: "dropped prod".into() }));
        assert_eq!(watcher.observe(&result("t2", "ok", false)), None);
        let stop = watcher.observe(&result("t2", "ok", false)).unwrap();
        assert_eq!(stop.kind, StopKind::Integrity);
        let refusal = json!({"type": "system", "subtype": "permission_denied", "message": format!("{REAL_SERVER_REFUSAL}plugin:gh:github")});
        assert_eq!(watcher.observe(&refusal).unwrap().message, "refused a call to the real MCP server \"plugin:gh:github\", which shares a tool name with mocks/github/. You can run without that server, or remove the folder and use --allow-tools");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn trace_checks_compare_calls_with_the_call_log() {
        let dir = scratch("monitor-trace");
        let mocks = run_mocks(&dir);
        put(&mocks.call_log_path, "{\"ready\":\"abc123\",\"server\":\"github\"}\n{\"nonce\":\"abc123\",\"seq\":0,\"server\":\"github\",\"tool\":\"get\",\"responder\":\"fixed\",\"input\":{\"id\":1},\"verdict\":\"ok\",\"output\":\"x\",\"ms\":1}\n{\"nonce\":\"zzz\",\"seq\":0,\"server\":\"github\",\"tool\":\"get\",\"responder\":\"fixed\",\"input\":{},\"verdict\":\"ok\",\"output\":\"x\",\"ms\":1}\n");
        let log = read_call_log(&mocks.call_log_path, "abc123");
        assert_eq!(log.records.len(), 1);
        let mut calls = vec![
            call("a", "mcp__plugin_gh_github__get", json!({"id": 1}), Some("x"), Some(false)),
            call("b", "mcp__plugin_gh_github__get", json!({"id": 2}), Some("MCP error -32000: Connection closed"), Some(true)),
            call("c", "mcp__plugin_gh_github__list", json!({}), Some("nope"), Some(true)),
            call("d", "mcp__plugin_gh_github__ask", json!({}), None, None),
        ];
        tag_calls(&mut calls, &mocks);
        assert_eq!(calls[1].mock.as_ref().unwrap().verdict, "tool_error");
        assert_eq!(calls[3].mock.as_ref().unwrap().verdict, "no_result");
        assert!(calls[2].mock.is_none());
        assert_eq!(unserved_check(&calls, Some(&log.records), &mocks, None).unwrap(), "a call to mocked github/get was answered by the child's MCP client, not the stand-in \u{2014} the stand-in died and could not be respawned; the run is not graded");
        assert_eq!(unserved_check(&calls[..1], Some(&log.records), &mocks, None), None);
        assert!(unserved_check(&calls, None, &mocks, None).unwrap().starts_with("the mock call log exceeded 16 MiB"));
        assert_eq!(tally(&calls, &mocks), MockTally { total: 3, errors: 1, unmocked: vec![("github/list".into(), 1)] });
        assert_eq!(outcome_event(None, Some("mock agent responder failed (x)")), "agent_relay_failed");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn answers_integrity_finds_altered_and_unseen_answers() {
        let mocks = run_mocks(Path::new("/nonexistent"));
        let answer = |input: Value, output: &str| RelayAnswer {
            server: "github".into(),
            tool: "ask".into(),
            input_key: super::super::relay::input_key(&input).unwrap(),
            verdict: Verdict::Ok,
            output_key: output.into(),
        };
        let mut calls = vec![call("a", "mcp__plugin_gh_github__ask", json!({"q": 1}), Some("yes"), Some(false))];
        tag_calls(&mut calls, &mocks);
        assert_eq!(answers_integrity(&[answer(json!({"q": 1}), "yes")], &calls, false, &mocks), AnswersCheck::default());
        let rewritten = answers_integrity(&[answer(json!({"q": 2}), "yes")], &calls, false, &mocks);
        assert_eq!(rewritten.inputs_rewritten, 1);
        assert_eq!(rewritten.mismatch, None);
        let altered = answers_integrity(&[answer(json!({"q": 1}), "no")], &calls, false, &mocks);
        assert!(altered.mismatch.unwrap().starts_with("mocks: github/ask: a result in the trace is not one the harness gave"));
        let extra = answers_integrity(&[answer(json!({"q": 1}), "yes"), answer(json!({"q": 3}), "maybe")], &calls, false, &mocks);
        assert_eq!(extra.mismatch.unwrap(), "mocks: github: the harness answered 1 agent mock call the trace does not show (the responder was reached other than through the mocked tools)");
    }
}
