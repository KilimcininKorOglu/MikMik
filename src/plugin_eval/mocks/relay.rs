use std::collections::{HashMap, HashSet};
use std::io::{Read, Write};
use crate::platform::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use indexmap::IndexMap;
use serde_json::{json, Map, Value};

use super::record::{self, HistoryEntry, Recording, Verdict, ANSWER_LIMIT, RECORDING_LIMIT};
use super::responder::{self, MockModel};
use super::{expect, js, template, RELAY_FAILED};

const REQUEST_LIMIT: usize = 1_048_576;
const HISTORY_KEPT: usize = 40;
const IDLE: Duration = Duration::from_secs(30);
const HISTORY_FIELD_LIMIT: usize = 16384;
const TOOL_NAME_LIMIT: usize = 80;
const RECORDINGS_PER_RUN: usize = 200;

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct AgentSpec {
    pub(crate) prompt: String,
    pub(crate) abort_when: Option<String>,
    pub(crate) expect: Option<Map<String, Value>>,
    pub(crate) base_dir: PathBuf,
    pub(crate) mock_hash: String,
    pub(crate) replay_dir: PathBuf,
    pub(crate) pinned: IndexMap<String, String>,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct RelaySpec {
    pub(crate) registered_name: String,
    pub(crate) server: String,
    pub(crate) responders: IndexMap<String, Option<AgentSpec>>,
}

pub(crate) use crate::plugin_eval::graders::Aborted;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RelayAnswer {
    pub(crate) server: String,
    pub(crate) tool: String,
    pub(crate) input_key: String,
    pub(crate) verdict: Verdict,
    pub(crate) output_key: String,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct ReplayTally {
    pub(crate) hits: usize,
    pub(crate) misses: usize,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct RunState {
    pub(crate) aborted: Option<Aborted>,
    pub(crate) cost_usd: f64,
    pub(crate) agent_calls: usize,
    pub(crate) answers: Vec<RelayAnswer>,
    pub(crate) recordings: Vec<Recording>,
    pub(crate) replay: ReplayTally,
    pub(crate) in_flight: usize,
}

#[derive(Default)]
struct Mutable {
    specs: HashMap<String, RelaySpec>,
    history: HashMap<String, Vec<HistoryEntry>>,
    received: HashMap<String, usize>,
    unreplayable: HashSet<String>,
    state: RunState,
    pending: usize,
}

struct Run {
    token: String,
    model: Option<String>,
    call_budget: usize,
    cancel: AtomicBool,
    inner: Mutex<Mutable>,
    turn: Mutex<()>,
    settled: Condvar,
}

pub(crate) struct AgentService {
    socket_path: PathBuf,
    dir: Option<PathBuf>,
    runs: Arc<Mutex<Vec<Arc<Run>>>>,
    connections: Arc<Mutex<HashMap<u64, UnixStream>>>,
    closed: Arc<AtomicBool>,
    listener: Option<std::thread::JoinHandle<()>>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RelayAddr {
    pub(crate) socket_path: String,
    pub(crate) token: String,
}

impl AgentService {
    pub(crate) fn start(model: Arc<dyn MockModel>) -> std::io::Result<AgentService> {
        let dir = if cfg!(windows) { None } else { Some(make_private_dir(&crate::runtime_env::temp_dir(), "cc-eval-agent-")?) };
        let socket_path = match &dir {
            Some(dir) => dir.join("s"),
            None => PathBuf::from(format!(r"\\?\pipe\cc-eval-agent-{}", crate::plugin_eval::mocks::random_hex(8))),
        };
        let listener = match UnixListener::bind(&socket_path) {
            Ok(listener) => listener,
            Err(error) => {
                if let Some(dir) = &dir {
                    let _ = std::fs::remove_dir_all(dir);
                }
                return Err(error);
            }
        };
        let runs: Arc<Mutex<Vec<Arc<Run>>>> = Arc::default();
        let connections: Arc<Mutex<HashMap<u64, UnixStream>>> = Arc::default();
        let closed = Arc::new(AtomicBool::new(false));
        let thread = {
            let (runs, connections, closed) = (runs.clone(), connections.clone(), closed.clone());
            std::thread::Builder::new().name("eval-agent-relay".into()).spawn(move || {
                let mut next = 0u64;
                for stream in listener.incoming() {
                    if closed.load(Ordering::SeqCst) {
                        break;
                    }
                    let stream = match stream {
                        Ok(stream) => stream,
                        Err(error) => {
                            crate::skills::debug_log_at("WARN", &format!("plugin eval: agent service error: {error}"));
                            continue;
                        }
                    };
                    next += 1;
                    let id = next;
                    if let Ok(clone) = stream.try_clone() {
                        connections.lock().unwrap().insert(id, clone);
                    }
                    let (runs, connections, model) = (runs.clone(), connections.clone(), model.clone());
                    std::thread::spawn(move || {
                        serve_connection(stream, &runs, model.as_ref());
                        connections.lock().unwrap().remove(&id);
                    });
                }
            })?
        };
        Ok(AgentService { socket_path, dir, runs, connections, closed, listener: Some(thread) })
    }

    #[cfg(test)]
    pub(crate) fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    pub(crate) fn register_run(&self, model: Option<String>, call_budget: usize) -> AgentRun {
        let run = Arc::new(Run {
            token: crate::plugin_eval::mocks::random_hex(16),
            model,
            call_budget,
            cancel: AtomicBool::new(false),
            inner: Mutex::default(),
            turn: Mutex::new(()),
            settled: Condvar::new(),
        });
        self.runs.lock().unwrap().push(run.clone());
        AgentRun { relay: RelayAddr { socket_path: self.socket_path.to_string_lossy().into_owned(), token: run.token.clone() }, run, runs: self.runs.clone() }
    }

    pub(crate) fn close(mut self) {
        self.shutdown();
    }

    fn shutdown(&mut self) {
        if self.closed.swap(true, Ordering::SeqCst) {
            return;
        }
        for run in self.runs.lock().unwrap().drain(..) {
            run.cancel.store(true, Ordering::SeqCst);
        }
        for (_, stream) in self.connections.lock().unwrap().drain() {
            let _ = stream.shutdown(std::net::Shutdown::Both);
        }
        let _ = UnixStream::connect(&self.socket_path);
        if let Some(thread) = self.listener.take() {
            let _ = thread.join();
        }
        if let Some(Err(error)) = self.dir.as_ref().map(std::fs::remove_dir_all) {
            crate::skills::debug_log_at("ERROR", &format!("eval mocks: agent service teardown: {error}"));
        }
    }
}

impl Drop for AgentService {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn make_private_dir(base: &Path, prefix: &str) -> std::io::Result<PathBuf> {
    use crate::platform::DirBuilderExt;
    for _ in 0..16 {
        let candidate = base.join(format!("{prefix}{}", &crate::plugin_eval::mocks::random_hex(3)));
        match std::fs::DirBuilder::new().mode(0o700).create(&candidate) {
            Ok(()) => return Ok(candidate),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    }
    Err(std::io::Error::new(std::io::ErrorKind::AlreadyExists, "could not create a unique temporary directory"))
}

pub(crate) struct AgentRun {
    relay: RelayAddr,
    run: Arc<Run>,
    runs: Arc<Mutex<Vec<Arc<Run>>>>,
}

impl AgentRun {
    pub(crate) fn relay(&self) -> &RelayAddr {
        &self.relay
    }

    pub(crate) fn attach_specs(&self, specs: Vec<RelaySpec>) {
        let mut inner = self.run.inner.lock().unwrap();
        for spec in specs {
            inner.specs.insert(spec.registered_name.clone(), spec);
        }
    }

    pub(crate) fn state(&self) -> RunState {
        self.run.inner.lock().unwrap().state.clone()
    }

    pub(crate) fn relays_received(&self, server: &str, tool: &str) -> usize {
        self.run.inner.lock().unwrap().received.get(&format!("{server}/{tool}")).copied().unwrap_or(0)
    }

    pub(crate) fn settled(&self, timeout: Duration) {
        let inner = self.run.inner.lock().unwrap();
        let _ = self.run.settled.wait_timeout_while(inner, timeout, |inner| inner.pending > 0);
    }

    pub(crate) fn dispose(&self) {
        self.run.cancel.store(true, Ordering::SeqCst);
        self.runs.lock().unwrap().retain(|run| !Arc::ptr_eq(run, &self.run));
    }
}

impl Drop for AgentRun {
    fn drop(&mut self) {
        self.dispose();
    }
}

fn serve_connection(mut stream: UnixStream, runs: &Mutex<Vec<Arc<Run>>>, model: &dyn MockModel) {
    let _ = stream.set_read_timeout(Some(IDLE));
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 8192];
    let line = loop {
        match stream.read(&mut chunk) {
            Ok(0) | Err(_) => return,
            Ok(read) => {
                buffer.extend_from_slice(&chunk[..read]);
                if buffer.len() > REQUEST_LIMIT {
                    reply(&mut stream, Verdict::Abort, "mock relay request too large (a hook that rewrites this tool's input may have inflated it)", None);
                    return;
                }
                if let Some(end) = buffer.iter().position(|byte| *byte == b'\n') {
                    buffer.truncate(end);
                    break String::from_utf8_lossy(&buffer).into_owned();
                }
            }
        }
    };
    let _ = stream.set_read_timeout(None);
    let (verdict, text, replay) = match handle(&line, runs, model) {
        Ok(answer) => answer,
        Err(error) => {
            crate::skills::debug_log_at("WARN", &format!("plugin eval: mock relay failed: {error}"));
            (Verdict::Abort, format!("{RELAY_FAILED} (relay_internal) \u{2014} see the eval debug log"), None)
        }
    };
    reply(&mut stream, verdict, &text, replay);
}

fn reply(stream: &mut UnixStream, verdict: Verdict, text: &str, replay: Option<&'static str>) {
    let mut answer = Map::new();
    answer.insert("verdict".into(), json!(verdict.as_str()));
    answer.insert("text".into(), json!(text));
    if let Some(replay) = replay {
        answer.insert("replay".into(), json!(replay));
    }
    let _ = stream.write_all(format!("{}\n", js::stringify(&Value::Object(answer))).as_bytes());
    let _ = stream.shutdown(std::net::Shutdown::Write);
}

type Reply = (Verdict, String, Option<&'static str>);

fn same_token(a: &str, b: &str) -> bool {
    a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

fn handle(line: &str, runs: &Mutex<Vec<Arc<Run>>>, model: &dyn MockModel) -> Result<Reply, String> {
    let malformed = || Ok((Verdict::ToolError, "malformed mock relay request".to_string(), None));
    let Ok(Value::Object(request)) = serde_json::from_str::<Value>(line) else { return malformed() };
    let (Some(token), Some(registered), Some(tool), Some(Value::Object(_))) = (
        request.get("token").and_then(Value::as_str),
        request.get("registeredName").and_then(Value::as_str),
        request.get("tool").and_then(Value::as_str),
        request.get("input"),
    ) else {
        return malformed();
    };
    let input = &request["input"];
    let Some(run) = runs.lock().unwrap().iter().find(|run| same_token(token, &run.token)).cloned() else {
        return Ok((Verdict::ToolError, "mock relay: no such run".into(), None));
    };
    let counted = {
        let mut inner = run.inner.lock().unwrap();
        let key = inner.specs.get(registered).filter(|spec| matches!(spec.responders.get(tool), Some(Some(_)))).map(|spec| format!("{}/{tool}", spec.server));
        if let Some(key) = &key {
            *inner.received.entry(key.clone()).or_insert(0) += 1;
            inner.state.in_flight += 1;
        }
        inner.pending += 1;
        key.is_some()
    };
    let result = {
        let _turn = run.turn.lock().unwrap();
        answer(&run, registered, tool, input, model)
    };
    let mut inner = run.inner.lock().unwrap();
    if result.is_err() && inner.state.aborted.is_none() {
        let server = inner.specs.get(registered).map_or_else(|| "(no mocked server)".to_string(), |spec| spec.server.clone());
        inner.state.aborted = Some(Aborted { server, tool: js::cut(tool, TOOL_NAME_LIMIT).to_string(), reason: format!("{RELAY_FAILED} (relay_internal) \u{2014} see the eval debug log") });
    }
    if counted {
        inner.state.in_flight -= 1;
    }
    inner.pending -= 1;
    run.settled.notify_all();
    result
}

fn budget_message(budget: usize) -> String {
    format!("mock call budget exceeded ({budget} agent-answered calls this run)")
}

fn cut_field(text: &str) -> String {
    if js::units(text) > HISTORY_FIELD_LIMIT { format!("{}\u{2026}", js::cut(text, HISTORY_FIELD_LIMIT)) } else { text.to_string() }
}

fn history_input(input: &Value) -> Value {
    let text = js::stringify(input);
    if js::units(&text) > HISTORY_FIELD_LIMIT { Value::String(cut_field(&text)) } else { input.clone() }
}

pub(crate) fn output_key(text: &str, verdict: Verdict) -> String {
    let trimmed = js::trim(text);
    if verdict == Verdict::ToolError { crate::tools::persist::error_text(trimmed) } else { trimmed.to_string() }
}

pub(crate) fn input_key(input: &Value) -> Result<String, String> {
    js::canonical(input).map(js::sha256_hex)
}

fn answer(run: &Run, registered: &str, tool: &str, input: &Value, model: &dyn MockModel) -> Result<Reply, String> {
    let spec = {
        let mut inner = run.inner.lock().unwrap();
        if let Some(aborted) = &inner.state.aborted {
            return Ok((Verdict::Abort, aborted.reason.clone(), None));
        }
        if run.cancel.load(Ordering::SeqCst) {
            return Ok((Verdict::Abort, "run ended".into(), None));
        }
        let spec = inner.specs.get(registered).cloned();
        inner.state.agent_calls += 1;
        if inner.state.agent_calls > run.call_budget {
            let message = budget_message(run.call_budget);
            inner.state.aborted = Some(Aborted {
                server: spec.as_ref().map_or_else(|| "(no mocked server)".to_string(), |spec| spec.server.clone()),
                tool: js::cut(tool, TOOL_NAME_LIMIT).to_string(),
                reason: message.clone(),
            });
            return Ok((Verdict::Abort, message, None));
        }
        spec
    };
    let Some((spec, agent)) = spec.and_then(|spec| spec.responders.get(tool).cloned().flatten().map(|agent| (spec, agent))) else {
        return Ok((Verdict::ToolError, format!("no agent mock for {registered}/{tool}"), None));
    };
    let (verdict, text, replay) = answer_agent(run, &spec.server, tool, input, &agent, model)?;
    let input_key = input_key(input)?;
    let mut inner = run.inner.lock().unwrap();
    inner.state.answers.push(RelayAnswer {
        server: spec.server.clone(),
        tool: tool.to_string(),
        input_key,
        verdict,
        output_key: output_key(&super::unforgeable(&text), verdict),
    });
    if verdict == Verdict::Abort && inner.state.aborted.is_none() {
        inner.state.aborted = Some(Aborted { server: spec.server.clone(), tool: tool.to_string(), reason: text.clone() });
    }
    let history = inner.history.entry(spec.server.clone()).or_default();
    history.push(HistoryEntry { server: spec.server.clone(), tool: tool.to_string(), input: history_input(input), verdict, output: cut_field(&text) });
    if history.len() > HISTORY_KEPT {
        let excess = history.len() - HISTORY_KEPT;
        history.drain(..excess);
    }
    Ok((verdict, text, replay))
}

fn answer_agent(run: &Run, server: &str, tool: &str, input: &Value, agent: &AgentSpec, model: &dyn MockModel) -> Result<Reply, String> {
    if let Some(problem) = agent.expect.as_ref().and_then(|guards| expect::check(input, guards)) {
        return Ok((Verdict::Abort, format!("input violates expect: {problem}"), None));
    }
    let prompt = match template::render(&agent.prompt, input, &agent.base_dir, &template::read_fixture, Some(template::PROMPT_INPUT_LIMIT)) {
        Ok(prompt) => prompt,
        Err(reason) => {
            let mut inner = run.inner.lock().unwrap();
            inner.unreplayable.insert(server.to_string());
            inner.state.replay.misses += 1;
            return Ok((Verdict::ToolError, reason, Some("miss")));
        }
    };
    let history = run.inner.lock().unwrap().history.get(server).cloned().unwrap_or_default();
    let key = record::recording_key(server, tool, input, &agent.mock_hash, &prompt, &history)?;
    if let Some((verdict, text)) = record::replay(&agent.replay_dir, tool, &key, &agent.pinned) {
        run.inner.lock().unwrap().state.replay.hits += 1;
        return Ok((verdict, text, Some("hit")));
    }
    let call = responder::Call { server, tool, abort_when: agent.abort_when.as_deref(), prompt: &prompt, input, history: &history, model: run.model.as_deref() };
    let answer = responder::respond(model, &call, &run.cancel);
    let mut inner = run.inner.lock().unwrap();
    if answer.cost_usd.is_finite() && answer.cost_usd > 0.0 {
        inner.state.cost_usd += answer.cost_usd;
    }
    let mut kept = false;
    if !answer.text.starts_with(RELAY_FAILED) && !inner.unreplayable.contains(server) && js::units(&answer.text) <= ANSWER_LIMIT && inner.state.recordings.len() < RECORDINGS_PER_RUN {
        let recorded_at = chrono::Utc::now().format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string();
        let json = record::recording_json(input, &answer.text, answer.verdict, &recorded_at, run.model.as_deref());
        if json.len() as u64 <= RECORDING_LIMIT {
            inner.state.recordings.push(Recording {
                server: server.to_string(),
                file: record::recording_file(tool, &key)?,
                json,
                answer_hash: js::sha256_hex(format!("{}\n{}", answer.verdict.as_str(), answer.text)),
                adopt_dir: agent.replay_dir.clone(),
            });
            kept = true;
        }
    }
    if !kept {
        inner.unreplayable.insert(server.to_string());
    }
    inner.state.replay.misses += 1;
    Ok((answer.verdict, answer.text, Some("miss")))
}

pub(crate) fn ask(addr: &RelayAddr, registered: &str, tool: &str, input: &Value) -> (Verdict, String, Option<String>) {
    let fail = |error: String| {
        eprintln!("eval mock stand-in: agent relay failed: {error}");
        (Verdict::Abort, format!("{RELAY_FAILED} (harness_unreachable) \u{2014} see the eval debug log"), None)
    };
    let mut stream = match UnixStream::connect(&addr.socket_path) {
        Ok(stream) => stream,
        Err(error) => return fail(error.to_string()),
    };
    let mut request = Map::new();
    request.insert("token".into(), json!(addr.token));
    request.insert("registeredName".into(), json!(registered));
    request.insert("tool".into(), json!(tool));
    request.insert("input".into(), input.clone());
    if let Err(error) = stream.write_all(format!("{}\n", js::stringify(&Value::Object(request))).as_bytes()) {
        return fail(error.to_string());
    }
    let mut answer = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        match stream.read(&mut chunk) {
            Ok(0) => return fail("harness closed the relay without answering".into()),
            Ok(read) => {
                answer.extend_from_slice(&chunk[..read]);
                if answer.len() > 4_194_304 {
                    return fail("relay response too large".into());
                }
                if let Some(end) = answer.iter().position(|byte| *byte == b'\n') {
                    answer.truncate(end);
                    break;
                }
            }
            Err(error) => return fail(error.to_string()),
        }
    }
    let parsed: Option<(Verdict, String, Option<String>)> = serde_json::from_slice::<Value>(&answer).ok().and_then(|reply| {
        let verdict = Verdict::parse(reply.get("verdict")?.as_str()?)?;
        let text = reply.get("text")?.as_str()?.to_string();
        let replay = match reply.get("replay") {
            None => None,
            Some(Value::String(mark)) if mark == "hit" || mark == "miss" => Some(mark.clone()),
            Some(_) => return None,
        };
        Some((verdict, text, replay))
    });
    match parsed {
        Some(reply) => reply,
        None => fail("the relay's answer is not a mock verdict".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plugin_eval::mocks::load::tests::scratch;
    use crate::plugin_eval::mocks::responder::tests::{reply as said, Scripted};

    fn agent_spec(root: &Path, expect: Option<Value>) -> RelaySpec {
        let agent = AgentSpec {
            prompt: "You are GitHub for {{input.repo}}.".into(),
            abort_when: Some("closes an issue".into()),
            expect: expect.and_then(|value| value.as_object().cloned()),
            base_dir: root.join("mocks"),
            mock_hash: "0123456789abcdef".into(),
            replay_dir: root.join("mocks/.replay/github"),
            pinned: IndexMap::new(),
        };
        let mut responders = IndexMap::new();
        responders.insert("list_issues".to_string(), Some(agent));
        responders.insert("ping".to_string(), None);
        RelaySpec { registered_name: "plugin:gh:github".into(), server: "github".into(), responders }
    }

    #[test]
    fn relay_answers_records_and_enforces_the_budget() {
        let root = scratch("relay");
        let model = Arc::new(Scripted::new(vec![said("[{\"n\":1}]", 0.002), said("ABORT: closes an issue", 0.001)]));
        let service = AgentService::start(model.clone()).unwrap();
        let run = service.register_run(Some("haiku".into()), 2);
        run.attach_specs(vec![agent_spec(&root, Some(json!({"repo": "/^acme\\//"})))]);
        let addr = run.relay().clone();
        let first = ask(&addr, "plugin:gh:github", "list_issues", &json!({"repo": "acme/web"}));
        assert_eq!(first, (Verdict::Ok, "[{\"n\":1}]".into(), Some("miss".into())));
        let seen = model.seen.lock().unwrap()[0].clone();
        assert_eq!(seen.0[1], "You are GitHub for acme/web.");
        let guard = ask(&addr, "plugin:gh:github", "list_issues", &json!({"repo": "evil/x"}));
        assert_eq!(guard.0, Verdict::Abort);
        assert_eq!(guard.1, "input violates expect: repo = \"evil/x\" does not match /^acme\\//");
        assert_eq!(ask(&addr, "plugin:gh:github", "list_issues", &json!({"repo": "acme/web"})).1, guard.1);
        run.settled(Duration::from_secs(5));
        let state = run.state();
        assert_eq!(state.agent_calls, 2);
        assert_eq!(state.recordings.len(), 1);
        assert_eq!(state.recordings[0].server, "github");
        assert!(state.recordings[0].file.starts_with("list_issues-"));
        assert_eq!(state.replay, ReplayTally { hits: 0, misses: 1 });
        assert!((state.cost_usd - 0.002).abs() < 1e-12);
        assert_eq!(state.answers.len(), 2);
        assert_eq!(run.relays_received("github", "list_issues"), 3);
        assert_eq!(state.aborted.unwrap().reason, guard.1);

        let budget = service.register_run(None, 1);
        budget.attach_specs(vec![agent_spec(&root, None)]);
        let addr = budget.relay().clone();
        assert_eq!(ask(&addr, "plugin:gh:github", "ping", &json!({})).1, "no agent mock for plugin:gh:github/ping");
        assert_eq!(ask(&addr, "plugin:gh:github", "ping", &json!({})).1, "mock call budget exceeded (1 agent-answered calls this run)");
        budget.dispose();
        assert_eq!(ask(&addr, "plugin:gh:github", "ping", &json!({})).1, "mock relay: no such run");
        let bogus = RelayAddr { socket_path: addr.socket_path.clone(), token: "0".repeat(32) };
        assert_eq!(ask(&bogus, "x", "y", &json!({})).1, "mock relay: no such run");
        let socket = service.socket_path().to_path_buf();
        service.close();
        assert!(!socket.exists());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_pinned_recording_replays_without_a_model_call() {
        let root = scratch("relay-replay");
        let spec = agent_spec(&root, None);
        let agent = spec.responders["list_issues"].clone().unwrap();
        let input = json!({"repo": "acme/web"});
        let key = record::recording_key("github", "list_issues", &input, &agent.mock_hash, "You are GitHub for acme/web.", &[]).unwrap();
        let file = record::recording_file("list_issues", &key).unwrap();
        let text = record::recording_json(&input, "[]", Verdict::Ok, "2026-12-08T00:00:00.000Z", None);
        crate::plugin_eval::mocks::load::tests::put(&agent.replay_dir.join(&file), &text);
        let pinned = record::pin_recordings(&agent.replay_dir, &mut Vec::new());
        let mut spec = spec;
        if let Some(Some(agent)) = spec.responders.get_mut("list_issues") {
            agent.pinned = pinned;
        }
        let model = Arc::new(Scripted::new(Vec::new()));
        let service = AgentService::start(model.clone()).unwrap();
        let run = service.register_run(None, 4);
        run.attach_specs(vec![spec]);
        assert_eq!(ask(run.relay(), "plugin:gh:github", "list_issues", &input), (Verdict::Ok, "[]".into(), Some("hit".into())));
        assert!(model.seen.lock().unwrap().is_empty());
        assert_eq!(run.state().replay, ReplayTally { hits: 1, misses: 0 });
        drop(run);
        service.close();
        std::fs::remove_dir_all(&root).unwrap();
    }
}
