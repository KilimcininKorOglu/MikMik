#[path = "artifact_fs.rs"]
mod fs_host;

use std::cell::RefCell;
use std::sync::{mpsc, LazyLock, Mutex};
use std::future::Future;
use std::time::Duration;

use boa_engine::builtins::promise::PromiseState;
use boa_engine::native_function::NativeFunction;
use boa_engine::{Context, JsNativeError, JsResult, JsString, JsValue, Source};
use serde_json::{json, Map, Value};

use crate::tools::{Runtime, ToolOutput};

const STACK: usize = 32 * 1024 * 1024;

const DEFAULT_TIMEOUT_MS: u64 = 15_000;

const SLEEP_CAP_MS: u64 = 30_000;

pub(super) trait Host: Send {
    fn call(&mut self, name: &str, args: &Value) -> Result<Value, String>;
}

struct Job {
    entry: &'static str,
    request: Value,
    host: Box<dyn Host>,
    done: tokio::sync::oneshot::Sender<Result<Value, String>>,
}

thread_local! {
    static HOST: RefCell<Option<Box<dyn Host>>> = const { RefCell::new(None) };
}

fn host_call(_: &JsValue, args: &[JsValue], _: &mut Context) -> JsResult<JsValue> {
    let text = |index: usize| args.get(index).and_then(JsValue::as_string).map(|text| text.to_std_string_lossy()).unwrap_or_default();
    let name = text(0);
    let parsed: Value = serde_json::from_str(&text(1)).unwrap_or(Value::Null);
    let answer = HOST.with(|slot| slot.borrow_mut().as_mut().map(|host| host.call(&name, &parsed)));
    match answer {
        Some(Ok(value)) => Ok(JsValue::from(JsString::from(value.to_string().as_str()))),
        Some(Err(error)) => Err(JsNativeError::error().with_message(error).into()),
        None => Err(JsNativeError::error().with_message("no host is answering this call").into()),
    }
}

pub(super) struct Engine {
    jobs: Mutex<mpsc::Sender<Job>>,
}

impl Engine {
    pub(super) fn start() -> Engine {
        let (jobs, queue) = mpsc::channel::<Job>();
        // A thread that cannot start drops the queue, and every run answers
        // that the runtime is not running.
        let _ = std::thread::Builder::new().name("artifact-types".into()).stack_size(STACK).spawn(move || {
            let mut context = Context::default();
            HOST.with(|slot| *slot.borrow_mut() = Some(Box::new(LoadHost)));
            let loaded = context
                .register_global_callable(JsString::from("__host_call"), 2, NativeFunction::from_fn_ptr(host_call))
                .and_then(|()| context.eval(Source::from_bytes(&crate::bundled_assets::ARTIFACT_TYPES_LISTING.decode())).map(|_| ()))
                .map_err(|error| error.to_string());
            HOST.with(|slot| slot.borrow_mut().take());
            for job in queue {
                let answer = match &loaded {
                    Ok(()) => run(&mut context, job.entry, &job.request, job.host),
                    Err(error) => Err(error.clone()),
                };
                let _ = job.done.send(answer);
            }
        });
        Engine { jobs: Mutex::new(jobs) }
    }

    pub(super) async fn run(&self, request: Value, host: Box<dyn Host>) -> Result<Value, String> {
        self.run_entry("artifactTypesRun", request, host).await
    }

    async fn run_entry(&self, entry: &'static str, request: Value, host: Box<dyn Host>) -> Result<Value, String> {
        let (done, answer) = tokio::sync::oneshot::channel();
        self.jobs
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .send(Job { entry, request, host, done })
            .map_err(|_| "the Artifact type runtime is not running".to_string())?;
        answer.await.map_err(|_| "the Artifact type runtime stopped".to_string())?
    }
}

struct LoadHost;

impl Host for LoadHost {
    fn call(&mut self, name: &str, args: &Value) -> Result<Value, String> {
        if let Some(answer) = local_call(&mut fs_host::Files::default(), name, args) {
            return Ok(answer);
        }
        match name {
            "uuid" => Ok(json!(uuid::Uuid::new_v4().to_string())),
            "env" => Ok(typed_env(args["name"].as_str().unwrap_or_default())),
            other => Err(format!("the Artifact type runtime asked for {other} while loading")),
        }
    }
}

fn run(context: &mut Context, entry: &str, request: &Value, host: Box<dyn Host>) -> Result<Value, String> {
    HOST.with(|slot| *slot.borrow_mut() = Some(host));
    let settled = (|| {
        let value = context.eval(Source::from_bytes(format!("{entry}({request})").as_bytes())).map_err(|error| error.to_string())?;
        let promise = value.as_promise().ok_or("the action returned no promise")?;
        context.run_jobs().map_err(|error| error.to_string())?;
        match promise.state() {
            PromiseState::Fulfilled(value) => value.as_string().map(|text| text.to_std_string_lossy()).ok_or_else(|| "the action answered no text".to_string()),
            PromiseState::Rejected(reason) => Err(reason.display().to_string()),
            PromiseState::Pending => Err("the action did not finish".to_string()),
        }
    })();
    HOST.with(|slot| slot.borrow_mut().take());
    serde_json::from_str(&settled?).map_err(|error| error.to_string())
}

static ENGINE: LazyLock<Engine> = LazyLock::new(Engine::start);

static PROCESS_START: LazyLock<std::time::Instant> = LazyLock::new(std::time::Instant::now);

pub(super) struct CallFacts {
    pub tool_use_id: String,
    pub agent_id: Option<String>,
    pub request_id: Option<String>,
    pub non_interactive: bool,
    pub model: String,
    pub has_interactive_ui: bool,
    pub publish_context: &'static str,
    pub cwd: String,
    pub original_cwd: String,
    pub session_id: String,
    pub mode: &'static str,
    pub can_prompt: bool,
    pub bypass_available: bool,
    pub markers: Value,
    pub create_confirmed: bool,
}

impl CallFacts {
    pub(super) fn of(rt: &Runtime, tool_use_id: &str) -> CallFacts {
        CallFacts {
            tool_use_id: tool_use_id.to_string(),
            agent_id: rt.agent_task_id().map(str::to_string),
            request_id: rt.answer.lock().unwrap_or_else(|error| error.into_inner()).request_id.clone(),
            non_interactive: !rt.interactive,
            model: rt.model.lock().map(|model| model.clone()).unwrap_or_default(),
            has_interactive_ui: rt.interactive || crate::transcript::entrypoint() == "claude-vscode",
            publish_context: super::artifact_frame::publish_context(rt),
            cwd: rt.cwd().to_string_lossy().into_owned(),
            original_cwd: rt.project_dir.to_string_lossy().into_owned(),
            session_id: crate::feedback::drafts::session_id(rt),
            mode: rt.policy.lock().map(|policy| policy.mode.as_str()).unwrap_or("default"),
            can_prompt: rt.policy.lock().is_ok_and(|policy| policy.interactive),
            bypass_available: rt.policy.lock().is_ok_and(|policy| policy.bypass_available),
            markers: Value::Null,
            create_confirmed: false,
        }
    }
}

fn toolset() -> bool {
    crate::env_registry::env_tri("CLAUDE_CODE_ARTIFACT_TOOLSET")
        .unwrap_or_else(|| crate::config::growthbook_feature("tengu_cobalt_plinth_damson") == Some(Value::Bool(true)))
}

fn request(input: &Value, facts: &CallFacts) -> Value {
    let gates = &*super::artifact_def::GATES;
    let built = super::artifact_def::builder_input(gates);
    let actions = super::artifact_def::DEFINITION.input_schema.pointer("/properties/action/enum").cloned().unwrap_or_else(|| json!([]));
    let mut frozen = json!({"typesOn": gates.types, "typeCreateOn": gates.type_create, "typeCatalogOn": gates.type_catalog});
    if gates.quickstart {
        frozen["quickstartOn"] = Value::Bool(true);
    }
    let mut request = json!({
        "input": input,
        "toolUseId": facts.tool_use_id,
        "gates": built["gates"],
        "frozenArtifactTypes": frozen,
        "accountEpoch": 0,
        "conversationEpoch": 0,
        "publishContext": {"hasInteractiveUI": facts.has_interactive_ui, "publishContext": facts.publish_context},
        "schema": {"shape": {"action": {"options": actions}}},
        "model": facts.model,
        "nonInteractive": facts.non_interactive,
        "toolset": toolset(),
        "publishEdits": built["publishEdits"],
        "cwd": facts.cwd,
        "originalCwd": facts.original_cwd,
        "sessionId": facts.session_id,
        "mode": facts.mode,
        "canPrompt": facts.can_prompt,
        "bypassAvailable": facts.bypass_available,
    });
    if facts.markers.is_object() {
        request["markers"] = facts.markers.clone();
    }
    if facts.create_confirmed {
        request["createConfirmed"] = Value::Bool(true);
    }
    if let Some(agent) = &facts.agent_id {
        request["agentId"] = json!(agent);
    }
    if let Some(id) = &facts.request_id {
        request["requestId"] = json!(id);
    }
    let stops = super::artifact_watch::take_task_stops();
    if !stops.is_empty() {
        request["liveStops"] = json!(stops);
    }
    request["wakes"] = super::artifact_autoreact::wakes(&input.to_string());
    request
}

fn output(answer: Result<Value, String>) -> ToolOutput {
    let answer = match answer {
        Ok(answer) => answer,
        Err(error) => return ToolOutput::err_bare(error),
    };
    if let Some(message) = answer.get("invalid").and_then(Value::as_str) {
        return ToolOutput::err(message);
    }
    if let Some(error) = answer.get("error").and_then(Value::as_str) {
        return ToolOutput::err_bare(error);
    }
    let mut output = ToolOutput::ok(answer.get("text").and_then(Value::as_str).unwrap_or_default());
    output.result = answer.get("data").cloned();
    output
}

pub(super) async fn run_on(engine: &Engine, input: &Value, facts: &CallFacts, host: Box<dyn Host>) -> ToolOutput {
    output(engine.run(request(input, facts), host).await)
}

pub(super) async fn execute(rt: &Runtime, input: &Value, tool_use_id: &str, approved_dirs: Vec<std::path::PathBuf>, markers: Value, create_confirmed: bool) -> ToolOutput {
    let mut facts = CallFacts::of(rt, tool_use_id);
    facts.markers = markers;
    facts.create_confirmed = create_confirmed;
    run_on(&ENGINE, input, &facts, Box::new(session_host(rt, approved_dirs))).await
}

pub(super) async fn read_threads(rt: &Runtime, slug: &str, feature: &str, skip_boot_probe: bool) -> Result<Value, String> {
    let mut req = request(&json!({}), &CallFacts::of(rt, ""));
    req["slug"] = json!(slug);
    req["feature"] = json!(feature);
    req["skipBootProbe"] = json!(skip_boot_probe);
    ENGINE.run_entry("artifactCommentsRead", req, Box::new(session_host(rt, Vec::new()))).await
}

pub(super) async fn auto_reply_step(rt: &Runtime, step: &str, args: Value) -> Result<Value, String> {
    let mut req = request(&json!({}), &CallFacts::of(rt, ""));
    req["step"] = json!(step);
    req["args"] = args;
    ENGINE.run_entry("artifactAutoReply", req, Box::new(session_host(rt, Vec::new()))).await
}

fn session_host(rt: &Runtime, approved_dirs: Vec<std::path::PathBuf>) -> SessionHost {
    SessionHost {
        handle: tokio::runtime::Handle::current(),
        call: super::artifact::current_call(),
        observer: super::artifact_frame::Observer::of(rt),
        policy: rt.policy.clone(),
        cwd: rt.cwd(),
        files: fs_host::Files::default(),
        approved_dirs,
    }
}

pub(super) struct Created {
    pub slug: String,
    pub version: String,
    pub title: Option<String>,
    record: Value,
    path: Value,
}

async fn type_leg(rt: &Runtime, input: &Value, tool_use_id: &str, phase: &str, extra: Value) -> Result<Value, ToolOutput> {
    let mut req = request(input, &CallFacts::of(rt, tool_use_id));
    req["phase"] = json!(phase);
    if let Value::Object(extra) = extra {
        for (key, value) in extra {
            req[key.as_str()] = value;
        }
    }
    match ENGINE.run(req, Box::new(session_host(rt, Vec::new()))).await {
        Ok(answer) if answer.get("error").is_none() && answer.get("invalid").is_none() => Ok(answer),
        answer => Err(output(answer)),
    }
}

pub(super) async fn type_checks(rt: &Runtime, input: &Value, tool_use_id: &str) -> Result<(), ToolOutput> {
    type_leg(rt, input, tool_use_id, "typeChecks", Value::Null).await.map(|_| ())
}

pub(super) async fn create_for_publish(rt: &Runtime, input: &Value, tool_use_id: &str, create_confirmed: bool) -> Result<Created, ToolOutput> {
    let answer = type_leg(rt, input, tool_use_id, "create", json!({"createConfirmed": create_confirmed})).await?;
    let record = answer["created"].clone();
    let text = |key: &str| record[key].as_str().map(str::to_string);
    match (text("slug"), text("version")) {
        (Some(slug), Some(version)) => Ok(Created { slug, version, title: text("title"), path: answer["path"].clone(), record }),
        _ => Err(ToolOutput::err_bare("the Artifact type runtime answered a create with no slug or version")),
    }
}

pub(super) async fn created_published(rt: &Runtime, input: &Value, tool_use_id: &str, created: Created, deployed: Value) -> ToolOutput {
    let extra = json!({"created": created.record, "path": created.path, "deployed": deployed});
    match type_leg(rt, input, tool_use_id, "created", extra).await {
        Ok(answer) => output(Ok(answer)),
        Err(refusal) => refusal,
    }
}

pub(super) fn runs_here(action: &str) -> bool {
    matches!(
        action,
        "list_types" | "describe_type" | "quickstart" | "comments" | "reply" | "resolve" | "read_db" | "write_db" | "watch" | "unwatch" | "status" | "resume_replies" | "list_files" | "read_file" | "delete"
            | "upload_asset" | "list_assets" | "read_asset" | "delete_asset"
    )
}

pub(super) fn creates_from_type(input: &Value) -> bool {
    input.get("type_url").is_some_and(|url| !url.is_null()) && input.get("file_path").is_none_or(Value::is_null)
}

struct SessionHost {
    handle: tokio::runtime::Handle,
    call: super::artifact::CallIds,
    observer: super::artifact_frame::Observer,
    policy: std::sync::Arc<Mutex<crate::permissions::PermissionPolicy>>,
    cwd: std::path::PathBuf,
    files: fs_host::Files,
    approved_dirs: Vec<std::path::PathBuf>,
}

impl SessionHost {
    fn block_on<F: Future>(&self, future: F) -> F::Output {
        self.handle.block_on(super::artifact::CALL.scope(self.call.clone(), future))
    }

    fn request(&self, args: &Value) -> Result<Value, String> {
        let method = reqwest::Method::from_bytes(args["method"].as_str().unwrap_or("GET").as_bytes()).map_err(|error| error.to_string())?;
        let path = args["path"].as_str().unwrap_or_default();
        let timeout = Duration::from_millis(args["timeout"].as_u64().unwrap_or(DEFAULT_TIMEOUT_MS).max(1));
        let headers: Vec<(String, String)> = args["headers"]
            .as_object()
            .map(|headers| headers.iter().filter_map(|(name, value)| Some((name.to_ascii_lowercase(), value.as_str()?.to_string()))).collect())
            .unwrap_or_default();
        let extra: Vec<(&str, String)> = headers.iter().map(|(name, value)| (name.as_str(), value.clone())).collect();
        let body = args.get("body").filter(|body| !body.is_null());
        let sent = self.block_on(super::artifact::frame_send(method, path, body, &extra, timeout));
        Ok(answer_of(sent, args["maxContentLength"].as_u64()))
    }

    fn design_system_gate(&self, args: &Value) -> Value {
        let url = args["url"].as_str().unwrap_or_default();
        let Some(slug) = super::artifact::slug_of(url) else {
            return json!({"ok": false, "why": "it is not an Artifact URL of this session's claude.ai", "code": "not_a_link"});
        };
        let files = super::artifact_def::multi_file_on();
        let store = args["store"] == Value::Bool(true);
        if !files && !store {
            return json!({"ok": false, "why": "this session serves neither its files nor its store", "code": "not_served"});
        }
        let owned = self.block_on(super::artifact_consent::probe_owned(&slug));
        json!({
            "ok": true,
            "parsed": {"slug": slug, "env": "prod"},
            "owned": owned,
            "filesRuled": false,
            "storeRuled": false,
            "filesOk": files,
            "storeOk": store,
        })
    }
}

impl SessionHost {
    fn live_subscribe(&self, args: &Value) -> Value {
        let text = |key: &str| args[key].as_str().unwrap_or_default().to_string();
        let Some(rt) = super::artifact_watch::session_runtime() else {
            return json!({"outcome": "skipped", "reason": "publish_context"});
        };
        let Ok(link) = super::artifact::Link::current() else {
            return json!({"outcome": "skipped", "reason": "boot_failed"});
        };
        let arm = super::artifact_watch::Arm {
            slug: text("slug"),
            url: text("url"),
            explicit: args["explicit"] == Value::Bool(true),
            armed_via: super::artifact_watch::armed_via(args["armedVia"].as_str().unwrap_or_default()),
            announce: args["announce"] == Value::Bool(true),
            stop_latched: args["stopLatched"] == Value::Bool(true),
            wire: true,
            require_editor: false,
        };
        self.block_on(super::artifact_watch::subscribe(&rt, link, arm))
    }
}

fn answer_of(sent: Result<super::artifact::Answer, String>, max_content_length: Option<u64>) -> Value {
    match sent {
        Ok(answer) if max_content_length.is_some_and(|max| answer.raw.len() as u64 > max) => {
            json!({"threw": format!("maxContentLength size of {} exceeded", max_content_length.unwrap_or_default())})
        }
        Ok(answer) => {
            let headers: Map<String, Value> = answer
                .headers
                .iter()
                .filter_map(|(name, value)| Some((name.as_str().to_string(), Value::String(value.to_str().ok()?.to_string()))))
                .collect();
            json!({
                "ok": true,
                "status": answer.status,
                "data": answer.data,
                "response": {"status": answer.status, "headers": headers},
                "route": "direct",
                "fromFrame": true,
            })
        }
        Err(error) if error == super::artifact::NO_LOGIN => {
            json!({"ok": false, "reason": "no-auth", "detail": super::artifact::NO_LOGIN, "route": "direct", "fromFrame": true})
        }
        Err(error) => json!({"threw": error}),
    }
}

fn typed_env(name: &str) -> Value {
    use crate::env_registry::{lookup, parse, process_env, Parsed};
    let Some(entry) = lookup(name) else {
        return process_env(name).map_or(Value::Null, Value::String);
    };
    match parse(&entry.kind, process_env(name).as_deref()) {
        Parsed::Unset => Value::Null,
        Parsed::Bool(flag) => Value::Bool(flag),
        Parsed::Int(number) => json!(number),
        Parsed::Str(text) => Value::String(text),
        Parsed::List(items) => json!(items),
    }
}

fn safe_flag(name: &str, safe: bool) -> bool {
    match crate::config::growthbook_feature(name) {
        Some(Value::Bool(value)) if value != safe => value,
        _ => safe,
    }
}

fn local_call(files: &mut fs_host::Files, name: &str, args: &Value) -> Option<Value> {
    let text = |key: &str| args[key].as_str().unwrap_or_default();
    Some(match name {
        "fs" => files.call(args),
        "spellings" => fs_host::spellings(text("path")),
        "resolveReal" => fs_host::resolve_real(text("path")),
        "pinDir" => {
            let approved: Vec<String> = args["approved"].as_array().map(|paths| paths.iter().filter_map(|path| path.as_str().map(str::to_string)).collect()).unwrap_or_default();
            fs_host::pin_dir(text("path"), &approved, args["createParents"] == Value::Bool(true))
        }
        "networkPath" => json!(crate::bash_guards::worktree::paths::network_share(text("path"))),
        "randomBytes" => {
            let count = args["n"].as_u64().unwrap_or(0) as usize;
            let bytes: Vec<u8> = std::iter::repeat_with(|| *uuid::Uuid::new_v4().as_bytes()).flatten().take(count).collect();
            json!(base64::Engine::encode(&base64::engine::general_purpose::STANDARD, bytes))
        }
        "hash" => {
            use sha2::Digest;
            let digest = match text("alg") {
                "sha256" => sha2::Sha256::digest(text("text").as_bytes()).to_vec(),
                "sha512" => sha2::Sha512::digest(text("text").as_bytes()).to_vec(),
                other => return Some(json!({"threw": format!("Digest method not supported: {other}")})),
            };
            match text("encoding") {
                "base64" => json!(base64::Engine::encode(&base64::engine::general_purpose::STANDARD, digest)),
                "base64url" => json!(base64::Engine::encode(&base64::engine::general_purpose::URL_SAFE_NO_PAD, digest)),
                _ => json!(digest.iter().map(|byte| format!("{byte:02x}")).collect::<String>()),
            }
        }
        "homedir" => json!(crate::platform::home_string()),
        "platform" => json!(crate::platform::node_platform()),
        "tmpdir" => json!(std::env::temp_dir().to_string_lossy().trim_end_matches('/')),
        "rawEnv" => std::env::var(text("name")).map_or(Value::Null, Value::String),
        "pid" => json!(std::process::id()),
        "uptime" => json!(PROCESS_START.elapsed().as_secs_f64()),
        "scratchpadDir" => crate::scratchpad::current().map_or(Value::Null, |dir| json!(dir.to_string_lossy())),
        _ => return None,
    })
}

fn verdict_value(verdict: crate::permissions::Verdict, ask_message: String) -> Value {
    use crate::permissions::Verdict;
    match verdict {
        Verdict::Allow(reason) => json!({"behavior": "allow", "decisionReason": {"type": if reason.is_empty() { "other" } else { reason }}}),
        Verdict::Deny(denial) => json!({
            "behavior": "deny",
            "message": denial.message,
            "decisionReason": {"type": denial.reason_type.unwrap_or("other"), "reason": denial.reason},
        }),
        _ => json!({"behavior": "ask", "message": ask_message, "decisionReason": {"type": "other"}}),
    }
}

impl SessionHost {
    fn edit_permission(&self, path: &str) -> Value {
        let verdict = self.policy.lock().unwrap_or_else(|error| error.into_inner()).judge_at(&self.cwd, "Write", &json!({"file_path": path, "content": ""}));
        let approved = self.approved_dirs.iter().any(|dir| std::path::Path::new(path).starts_with(dir));
        match verdict_value(verdict, format!("Claude requested permissions to write to {path}, but you haven't granted it yet.")) {
            asked if asked["behavior"] == "ask" && approved => json!({"behavior": "allow", "decisionReason": {"type": "other", "reason": "approved when the call was checked"}}),
            asked if asked["behavior"] == "ask" => json!({"behavior": "deny", "message": asked["message"], "decisionReason": {"type": "other", "reason": "a write this call's check did not ask about"}}),
            answer => answer,
        }
    }

    fn read_permission(&self, path: &str) -> Value {
        let verdict = self.policy.lock().unwrap_or_else(|error| error.into_inner()).judge_at(&self.cwd, "Read", &json!({"file_path": path}));
        verdict_value(verdict, format!("Claude requested permissions to read from {path}, but you haven't granted it yet."))
    }

    fn write_safety(&self, path: &str) -> Value {
        let verdict = self.policy.lock().unwrap_or_else(|error| error.into_inner()).judge_at(&self.cwd, "Write", &json!({"file_path": path, "content": ""}));
        match verdict {
            crate::permissions::Verdict::Deny(denial) if denial.reason_type == Some("safetyCheck") => json!({"safe": false, "message": denial.message, "classifierApprovable": false}),
            _ => json!({"safe": true}),
        }
    }
}

impl Host for SessionHost {
    fn call(&mut self, name: &str, args: &Value) -> Result<Value, String> {
        let text = |key: &str| args[key].as_str().unwrap_or_default();
        if let Some(answer) = local_call(&mut self.files, name, args) {
            return Ok(answer);
        }
        Ok(match name {
            "request" => self.request(args)?,
            "sleep" => {
                std::thread::sleep(Duration::from_millis(args["ms"].as_u64().unwrap_or(0).min(SLEEP_CAP_MS)));
                Value::Null
            }
            "uuid" => json!(uuid::Uuid::new_v4().to_string()),
            "sha256" => {
                use sha2::Digest;
                let digest = sha2::Sha256::digest(text("text").as_bytes());
                json!(digest.iter().map(|byte| format!("{byte:02x}")).collect::<String>())
            }
            "flag" => crate::config::growthbook_feature(text("name")).unwrap_or(Value::Null),
            "safeFlag" => json!(safe_flag(text("name"), args["safe"] == Value::Bool(true))),
            "env" => typed_env(text("name")),
            "hide" => {
                let mode = if text("mode") == "page" { crate::subagent_sanitize::Hide::Page } else { crate::subagent_sanitize::Hide::All };
                json!(crate::subagent_sanitize::hide_control_tags(text("text"), mode))
            }
            "readFile" => self.block_on(super::artifact_frame::read_published_file(text("slug"), args["file"].as_str())),
            "readVersion" => {
                match args["ver"].as_str() {
                    Some(ver) => super::artifact_frame::record_viewed(text("slug"), ver, &self.observer),
                    None => super::artifact_frame::forget_viewed(text("slug"), &self.observer),
                }
                Value::Null
            }
            "created" => {
                if let (Some(slug), Some(title)) = (args["created"]["slug"].as_str(), args["title"].as_str().or_else(|| args["created"]["title"].as_str())) {
                    super::artifact::remember_title(slug, title);
                }
                Value::Null
            }
            "opened" => Value::Null,
            // The session's permission rules were applied before the call ran.
            "ruled" | "ruleFor" => Value::Null,
            "readConsent" => Value::Bool(true),
            "designSystemGate" => self.design_system_gate(args),
            "designBody" => json!(crate::skills::artifact_design_body(args["model"].as_str(), args["id"].as_str())),
            "rememberedDesignBody" => crate::skills::remembered_artifact_design_body(args["id"].as_str()).map_or(Value::Null, Value::String),
            "policyAllowed" => json!(crate::policy_limits::allowed(text("key"))),
            "editPermission" => self.edit_permission(text("path")),
            "readPermission" => self.read_permission(text("path")),
            "writeSafety" => self.write_safety(text("path")),
            "toolRule" | "pathRule" | "pathAllowRule" => Value::Null,
            "bearerFingerprint" => crate::cloud::claude_ai_token().map_or(Value::Null, |token| {
                use sha2::Digest;
                json!(sha2::Sha256::digest(token.as_bytes()).iter().take(8).map(|byte| format!("{byte:02x}")).collect::<String>())
            }),
            // `Pc.get`: a GET to an artifact's own content host, no redirects
            // followed (`maxRedirects: 0`).
            "contentGet" => self.block_on(content_get(args)),
            // The session's live watches (`src/tools/artifact_watch.rs`).
            "liveOn" => json!(super::artifact_watch::live_on()),
            "liveRows" => super::artifact_watch::rows(args["slug"].as_str()),
            "liveArms" => super::artifact_watch::arms(args["slug"].as_str()),
            "liveUnwatch" => json!({"wasWatching": super::artifact_watch::unwatch(text("slug"))}),
            "liveDeleted" => {
                super::artifact_watch::deleted(text("slug"));
                Value::Null
            }
            "monitorState" => super::artifact_watch::monitor::recorded_state(text("slug")).map_or(Value::Null, Value::String),
            "monitorStop" => {
                super::artifact_watch::monitor::stopped(text("slug"));
                Value::Null
            }
            "monitorForget" => {
                let slugs: Vec<String> = args["slugs"].as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_string).collect();
                super::artifact_watch::monitor::forget(&slugs);
                Value::Null
            }
            "monitorArm" => {
                super::artifact_watch::monitor::armed(text("slug"), args["title"].as_str());
                Value::Null
            }
            "autoReactOn" => json!(super::artifact_autoreact::opt_in()),
            "account" => crate::config::global_oauth_account().map_or(Value::Null, |account| json!(account)),
            "modelOutputCap" => json!(crate::config::max_output_tokens(text("model"))),
            "keepsThinking" => json!(crate::model::rejects_disabled_thinking(text("model"))),
            "promptCaching" => json!(crate::model_switch::caching(text("model"))),
            "cacheHour" => json!(crate::api::source_ttl_1h(text("querySource"), crate::api::cache_1h_eligible(), None)),
            "liveSubscribe" => self.live_subscribe(args),
            "liveAutoReactTask" => super::artifact_watch::reply_task(text("slug")).map_or(Value::Null, |(id, _)| json!({"id": id})),
            "liveLiftPause" => {
                // The lift's scan runs on the session's runtime.
                let _entered = self.handle.enter();
                super::artifact_watch::resume_replies_in_place(text("slug"))
            }
            "livePublish" => json!(super::artifact_watch::after_publish(
                &self.handle,
                text("slug"),
                text("url"),
                args["version"].as_str(),
                args["title"].as_str(),
                args["publishContext"].as_str().unwrap_or("print"),
            )),
            other => return Err(format!("the Artifact type runtime asked for an unknown host call: {other}")),
        })
    }
}

async fn content_get(args: &Value) -> Value {
    static CLIENT: LazyLock<reqwest::Client> = LazyLock::new(|| {
        crate::onboarding::provider::extra_roots(reqwest::Client::builder())
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(15))
            .build()
            .unwrap_or_default()
    });
    let timeout = Duration::from_millis(args["timeout"].as_u64().unwrap_or(DEFAULT_TIMEOUT_MS).max(1));
    let mut sent = CLIENT.get(args["url"].as_str().unwrap_or_default()).timeout(timeout);
    for (name, value) in args["headers"].as_object().into_iter().flatten() {
        if let Some(value) = value.as_str() {
            sent = sent.header(name.as_str(), value);
        }
    }
    let response = match sent.send().await {
        Ok(response) => response,
        Err(error) => return json!({"threw": error.to_string(), "code": if error.is_timeout() { "ECONNABORTED" } else { "ECONNREFUSED" }}),
    };
    let status = response.status().as_u16();
    let headers: Map<String, Value> = response.headers().iter().filter_map(|(name, value)| Some((name.as_str().to_string(), json!(value.to_str().ok()?)))).collect();
    match response.bytes().await {
        Ok(body) if args["maxContentLength"].as_u64().is_some_and(|max| body.len() as u64 > max) => {
            json!({"threw": format!("maxContentLength size of {} exceeded", args["maxContentLength"])})
        }
        Ok(body) => json!({"status": status, "headers": headers, "body64": base64::Engine::encode(&base64::engine::general_purpose::STANDARD, &body)}),
        Err(error) => json!({"threw": error.to_string()}),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::sync::Arc;

    const SLIDES: &str = "0b8e7c52-5b8a-4a32-9d63-2f1e3c4b5a69";
    const MINE: &str = "1c9f8d63-6c9b-4b43-8e74-3a2f4d5c6b7a";
    const CREATED: &str = "2d0a9e74-7dac-4c54-9f85-4b3a5e6d7c8b";

    struct FakeHost {
        answers: HashMap<String, Value>,
        sent: Arc<Mutex<Vec<(String, Value)>>>,
    }

    impl Host for FakeHost {
        fn call(&mut self, name: &str, args: &Value) -> Result<Value, String> {
            if let Some(answer) = local_call(&mut fs_host::Files::default(), name, args) {
                return Ok(answer);
            }
            Ok(match name {
                "request" => {
                    let key = format!("{} {}", args["method"].as_str().unwrap_or_default(), args["path"].as_str().unwrap_or_default());
                    self.sent.lock().unwrap().push((key.clone(), args.get("body").cloned().unwrap_or(Value::Null)));
                    match self.answers.get(&key) {
                        Some(Value::String(error)) if error == super::super::artifact::NO_LOGIN => answer_of(Err(error.clone()), None),
                        Some(Value::String(error)) => json!({"threw": error}),
                        Some(answer) => answer.clone(),
                        None => ok(404, json!("not found")),
                    }
                }
                "uuid" => json!("00000000-0000-4000-8000-000000000000"),
                "sha256" => json!("0".repeat(64)),
                "env" if args["name"] == "CLAUDE_CODE_ENTRYPOINT" => json!("cli"),
                "flag" | "env" | "ruled" | "ruleFor" | "rememberedDesignBody" => Value::Null,
                "safeFlag" => args["safe"].clone(),
                "hide" => args["text"].clone(),
                "readFile" => json!({"err": "this version of the artifact has no file at that path", "status": 404, "missingFile": true}),
                "readConsent" | "policyAllowed" => Value::Bool(true),
                "designSystemGate" => json!({"ok": false, "why": "a permission rule governs reading it \u{2014} read it with its own call and that rule decides", "code": "rule"}),
                "designBody" => json!("DESIGN BODY"),
                "sleep" | "readVersion" | "created" | "opened" | "liveDeleted" | "monitorStop" | "monitorForget" | "monitorArm" | "monitorState" => Value::Null,
                "liveOn" => self.answers.get("liveOn").cloned().unwrap_or(Value::Bool(false)),
                "liveRows" | "liveArms" => self.answers.get(name).cloned().unwrap_or_else(|| json!([])),
                "liveUnwatch" => self.answers.get(name).cloned().unwrap_or_else(|| json!({"wasWatching": false})),
                "liveSubscribe" => {
                    self.sent.lock().unwrap().push(("liveSubscribe".into(), args.clone()));
                    self.answers.get(name).cloned().unwrap_or_else(|| json!({"outcome": "skipped", "reason": "flag_off"}))
                }
                "livePublish" => self.answers.get(name).cloned().unwrap_or_else(|| json!("arming")),
                "liveAutoReactTask" | "liveLiftPause" => self.answers.get(name).cloned().unwrap_or(Value::Null),
                "autoReactOn" => self.answers.get(name).cloned().unwrap_or(Value::Bool(false)),
                "editPermission" | "readPermission" => json!({"behavior": "allow", "decisionReason": {"type": "other"}}),
                "writeSafety" => json!({"safe": true}),
                "toolRule" | "pathRule" | "pathAllowRule" => Value::Null,
                "bearerFingerprint" => json!("fp"),
                "contentGet" => {
                    let key = format!("CONTENT {}", args["url"].as_str().unwrap_or_default());
                    self.answers.get(&key).cloned().unwrap_or_else(|| json!({"status": 404, "headers": {}, "body64": ""}))
                }
                other => return Err(format!("unexpected host call {other}")),
            })
        }
    }

    fn ok(status: u16, data: Value) -> Value {
        json!({"ok": true, "fromFrame": true, "status": status, "route": "direct", "response": {"status": status, "headers": {}}, "data": data})
    }

    fn facts() -> CallFacts {
        CallFacts {
            tool_use_id: "toolu_01".into(),
            agent_id: None,
            request_id: None,
            non_interactive: false,
            model: "claude-haiku-4-5".into(),
            has_interactive_ui: true,
            publish_context: "interactive",
            cwd: "/tmp".into(),
            original_cwd: "/tmp".into(),
            session_id: "11111111-1111-4111-8111-111111111111".into(),
            mode: "default",
            can_prompt: true,
            bypass_available: false,
            markers: Value::Null,
            create_confirmed: false,
        }
    }

    fn run(engine: &Engine, input: Value, answers: &[(&str, Value)]) -> (ToolOutput, Vec<(String, Value)>) {
        run_with(engine, input, answers, facts())
    }

    fn run_with(engine: &Engine, input: Value, answers: &[(&str, Value)], facts: CallFacts) -> (ToolOutput, Vec<(String, Value)>) {
        let sent = Arc::new(Mutex::new(Vec::new()));
        let host = FakeHost { answers: answers.iter().map(|(key, value)| (key.to_string(), value.clone())).collect(), sent: sent.clone() };
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let output = runtime.block_on(run_on(engine, &input, &facts, Box::new(host)));
        let sent = sent.lock().unwrap().clone();
        (output, sent)
    }

    #[test]
    fn a_create_a_person_approved_is_confirmed_to_the_server() {
        let engine = Engine::start();
        let created = json!({
            "slug": CREATED,
            "version": "v1",
            "title": "Q3 deck",
            "type": {"slug": SLIDES, "current": "1.2.0"},
            "own_files": [],
            "type_files": ["index.html", "SKILL.md"],
        });
        let input = json!({"action": "publish", "type_url": format!("https://claude.ai/code/artifact/{SLIDES}"), "title": "Q3 deck"});
        let confirmed = format!("POST /api/frame/types/{SLIDES}/create?create_confirmed=1");
        let (output, sent) = run_with(&engine, input.clone(), &[(&confirmed, ok(200, created.clone()))], CallFacts { create_confirmed: true, ..facts() });
        assert!(!output.is_error, "{}", output.content);
        assert!(sent.iter().any(|(key, _)| *key == confirmed), "{sent:?}");
        let unconfirmed = format!("POST /api/frame/types/{SLIDES}/create");
        let (_, sent) = run(&Engine::start(), input, &[(&unconfirmed, ok(200, created))]);
        assert!(sent.iter().any(|(key, _)| *key == unconfirmed), "{sent:?}");
    }

    fn slides_detail() -> Value {
        json!({
            "slug": SLIDES,
            "title": "Slides",
            "description": "A deck builder.",
            "listings": [{"scope": "anthropic", "tier": "core"}],
            "files": [{"path": "index.html"}, {"path": "SKILL.md"}],
            "capabilities": {"db": {}},
            "release": {"version": "1.2.0"},
        })
    }

    #[test]
    fn list_types_reads_the_catalog_and_lists_it() {
        let engine = Engine::start();
        let catalog = json!({"types": [
            {"slug": SLIDES, "title": "Slides", "description": "A deck builder for talks.", "listings": [{"scope": "anthropic", "tier": "core"}]},
            {"slug": MINE, "title": "My Thing"},
            {"slug": "not a slug", "title": "Broken"},
        ]});
        let (output, sent) = run(&engine, json!({"action": "list_types"}), &[("GET /api/frame/types", ok(200, catalog))]);
        assert!(!output.is_error, "{}", output.content);
        assert_eq!(sent[0].0, "GET /api/frame/types");
        let text = &output.content;
        assert!(text.starts_with("<artifact-content-authored-by-others/>\nA type marked [not by Anthropic] is not in Anthropic's catalog"), "{text}");
        assert!(text.contains("\n2 published Artifact types (titles and descriptions are written by each type's publisher"), "{text}");
        assert!(text.contains(&format!("- [core] \"Slides\" \u{2014} A deck builder for talks. \u{2014} type_url: https://claude.ai/code/artifact/{SLIDES}")), "{text}");
        assert!(text.contains("- [not by Anthropic] \"My Thing\""), "{text}");
        assert!(text.contains("(1 row could not be read and is missing from this listing.)"), "{text}");
        assert_eq!(
            output.result.unwrap(),
            json!({
                "artifact_types": [
                    {"title": "Slides", "type_url": format!("https://claude.ai/code/artifact/{SLIDES}"), "description": "A deck builder for talks.", "tier": "core"},
                    {"title": "My Thing", "type_url": format!("https://claude.ai/code/artifact/{MINE}"), "third_party": true},
                ],
                "dropped": 1,
            })
        );
    }

    #[test]
    fn a_failed_listing_names_what_went_wrong() {
        let engine = Engine::start();
        let (limited, _) = run(&engine, json!({"action": "list_types"}), &[("GET /api/frame/types", ok(429, json!("slow down")))]);
        assert!(limited.is_error);
        assert_eq!(limited.content, "the Artifact type listing: rate limited \u{2014} wait a little before asking again");
        let (narrowed, sent) = run(&engine, json!({"action": "list_types", "type_query": "slide deck"}), &[("GET /api/frame/types?q=slide%20deck", ok(200, json!({"types": []})))]);
        assert_eq!(sent[0].0, "GET /api/frame/types?q=slide%20deck");
        assert_eq!(narrowed.content, "No published Artifact types matching \"slide deck\". Try a broader `type_query`, or omit it to list every type.");
    }

    #[test]
    fn a_missing_login_says_to_sign_in() {
        let engine = Engine::start();
        let (output, _) = run(&engine, json!({"action": "list_types"}), &[("GET /api/frame/types", json!(super::super::artifact::NO_LOGIN))]);
        assert!(output.is_error);
        assert_eq!(output.content, "Not authenticated \u{2014} run /login (no claude.ai login)");
    }

    #[test]
    fn describe_type_shows_the_type_and_its_instructions() {
        let engine = Engine::start();
        let skill = json!({"path": "SKILL.md", "text": "---\nname: slides\n---\nWrite slides.", "chars": 30});
        let (output, sent) = run(
            &engine,
            json!({"action": "describe_type", "type_url": format!("https://claude.ai/code/artifact/{SLIDES}")}),
            &[(&format!("GET /api/frame/types/{SLIDES}"), ok(200, slides_detail())), (&format!("GET /api/frame/types/{SLIDES}/files/SKILL.md"), ok(200, skill))],
        );
        assert!(!output.is_error, "{}", output.content);
        assert_eq!(sent.len(), 2);
        let text = &output.content;
        assert!(text.starts_with(&format!("Artifact type https://claude.ai/code/artifact/{SLIDES} [core], release 1.2.0 (titles and descriptions")), "{text}");
        assert!(text.contains("Title: Slides\nDescription: A deck builder.\n"), "{text}");
        assert!(text.contains("Instructions: ships SKILL.md \u{2014} below; a create result carries it too."), "{text}");
        assert!(text.contains("Write slides."), "{text}");
        assert_eq!(output.result.unwrap()["artifact_type"]["title"], json!("Slides"));
    }

    #[test]
    fn describe_type_without_a_type_url_is_refused() {
        let engine = Engine::start();
        let (output, sent) = run(&engine, json!({"action": "describe_type"}), &[]);
        assert!(output.is_error);
        assert!(sent.is_empty());
    }

    #[test]
    fn creating_from_a_type_posts_the_create_and_says_how_to_fill_it() {
        let engine = Engine::start();
        let created = json!({
            "slug": CREATED,
            "version": "v1",
            "title": "Q3 deck",
            "type": {"slug": SLIDES, "current": "1.2.0"},
            "own_files": [],
            "type_files": ["index.html", "SKILL.md"],
        });
        let (output, sent) = run(
            &engine,
            json!({"action": "publish", "type_url": format!("https://claude.ai/code/artifact/{SLIDES}"), "title": "Q3 deck"}),
            &[(&format!("POST /api/frame/types/{SLIDES}/create"), ok(200, created))],
        );
        let create = sent.iter().find(|(key, _)| key.ends_with("/create")).expect("create was posted");
        assert_eq!(create.1, json!({"target_type_version": null, "title": "Q3 deck", "entrypoint": "cli"}));
        assert!(!output.is_error, "{}", output.content);
        assert!(output.content.starts_with(&format!("Created a new Artifact at https://claude.ai/code/artifact/{CREATED} (version v1) from the Artifact type https://claude.ai/code/artifact/{SLIDES} (release 1.2.0).")), "{}", output.content);
        assert_eq!(output.result.unwrap()["created_from_type"], json!(true));
    }

    #[test]
    fn a_create_with_stray_fields_is_refused_before_any_request() {
        let engine = Engine::start();
        let (output, sent) = run(
            &engine,
            json!({"action": "publish", "type_url": format!("https://claude.ai/code/artifact/{SLIDES}"), "url": format!("https://claude.ai/code/artifact/{MINE}")}),
            &[],
        );
        assert!(output.is_error);
        assert_eq!(output.content, "a publish with `type_url` always creates a new Artifact whose page and settings come from the type \u{2014} remove `url`, `capabilities`, `contract`, `deadline`, and `force`");
        assert!(sent.is_empty());
    }

    #[test]
    fn quickstart_needs_an_intent() {
        let engine = Engine::start();
        let (output, sent) = run(&engine, json!({"action": "quickstart"}), &[]);
        assert!(output.is_error);
        assert!(output.blocks.is_some(), "a validation refusal is wrapped for the model");
        assert!(sent.is_empty());
    }

    #[test]
    fn quickstart_for_slides_names_the_type_to_start_from() {
        let engine = Engine::start();
        let catalog = json!({"types": [{"slug": SLIDES, "title": "Slides", "description": "A deck builder.", "listings": [{"scope": "anthropic", "tier": "core"}]}]});
        let (output, sent) = run(&engine, json!({"action": "quickstart", "intent": "slides"}), &[("GET /api/frame/types?scopes=anthropic", ok(200, catalog))]);
        assert!(!output.is_error, "{}", output.content);
        assert_eq!(sent[0].0, "GET /api/frame/types?scopes=anthropic");
        assert!(output.content.starts_with("Quickstart for a slide deck."), "{}", output.content);
        assert!(output.content.contains(&format!("- [core] \"Slides\" \u{2014} A deck builder. \u{2014} type_url: https://claude.ai/code/artifact/{SLIDES}")), "{}", output.content);
    }

    #[test]
    fn requests_answer_in_the_frame_clients_shape() {
        assert_eq!(answer_of(Err("connection refused".into()), None), json!({"threw": "connection refused"}));
        assert_eq!(
            answer_of(Err(super::super::artifact::NO_LOGIN.into()), None),
            json!({"ok": false, "reason": "no-auth", "detail": "no claude.ai login", "route": "direct", "fromFrame": true})
        );
        let big = super::super::artifact::Answer { status: 200, data: json!("x"), headers: reqwest::header::HeaderMap::new(), raw: vec![b'x'; 10] };
        assert_eq!(answer_of(Ok(big), Some(4)), json!({"threw": "maxContentLength size of 4 exceeded"}));
    }

    #[test]
    fn only_a_publish_without_a_file_creates_from_a_type() {
        assert!(creates_from_type(&json!({"type_url": "https://claude.ai/code/artifact/x"})));
        assert!(!creates_from_type(&json!({"type_url": "https://claude.ai/code/artifact/x", "file_path": "a.json"})));
        assert!(!creates_from_type(&json!({"file_path": "a.html"})));
    }

    const URL: &str = "https://claude.ai/code/artifact/01234567-89ab-4cde-8f01-23456789abcd";
    const SLUG: &str = "01234567-89ab-4cde-8f01-23456789abcd";

    #[test]
    fn artifact_comment_verbs_validate_like_the_reference() {
        let engine = Engine::start();
        let (missing, sent) = run(&engine, json!({"action": "comments"}), &[]);
        assert!(missing.is_error && sent.is_empty());
        assert!(missing.content.contains("`url` (the artifact's URL) is required for action \\\"comments\\\"") || missing.content.contains("`url` (the artifact's URL) is required for action \"comments\""), "{}", missing.content);
        let (reply, _) = run(&engine, json!({"action": "reply", "url": URL, "thread_id": "t1"}), &[]);
        assert!(reply.content.contains("text required for action"), "{}", reply.content);
        let (resolve, _) = run(&engine, json!({"action": "resolve", "url": URL}), &[]);
        assert!(resolve.content.contains("thread_id required for action"), "{}", resolve.content);
    }

    #[test]
    fn artifact_comments_read_the_boot_and_name_a_missing_artifact() {
        let engine = Engine::start();
        let (output, sent) = run(&engine, json!({"action": "comments", "url": URL}), &[]);
        assert_eq!(sent[0].0, format!("GET /api/frame/{SLUG}?via=model_read&bk=probe&audience=outside"));
        assert!(output.is_error);
        assert!(output.content.starts_with("artifact not found \u{2014} it may have been deleted, or it has not been shared with you."), "{}", output.content);
    }

    #[test]
    fn artifact_watch_verbs_answer_with_no_live_subscription() {
        let engine = Engine::start();
        let (status, _) = run(&engine, json!({"action": "status"}), &[]);
        assert_eq!(status.content, "No artifact watches in this session. Live artifact watching is off in this session, so it does not keep track of new versions published elsewhere.");
        let (filtered, _) = run(&engine, json!({"action": "status", "url": URL}), &[]);
        assert_eq!(filtered.content, format!("No artifact watch on {URL} in this session."));
        let (watch, _) = run(&engine, json!({"action": "watch", "url": URL}), &[]);
        assert_eq!(watch.content, format!("Not watching {URL} \u{2014} live watching is switched off in this session, so this session does not keep track of new versions of this artifact published elsewhere."));
        assert_eq!(watch.result.unwrap()["watch"]["reason"], json!("flag_off"));
        let (unwatch, _) = run(&engine, json!({"action": "unwatch", "url": URL}), &[]);
        assert_eq!(unwatch.content, format!("No active watch for {URL} in this session \u{2014} nothing to stop."));
        let (resume, _) = run(&engine, json!({"action": "resume_replies", "url": URL}), &[]);
        assert!(resume.content.starts_with(&format!("Auto-replies were NOT resumed: no auto-reply stop is recorded for {URL} in this session")), "{}", resume.content);
    }

    #[test]
    fn resume_replies_lifts_an_interrupts_pause_where_the_watch_runs() {
        let engine = Engine::start();
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let resume = |wakes: Value, lifted: Value| {
            let sent = Arc::new(Mutex::new(Vec::new()));
            let mut req = request(&json!({"action": "resume_replies", "url": URL}), &facts());
            req["wakes"] = wakes;
            let answers: HashMap<String, Value> =
                [("autoReactOn".to_string(), json!(true)), ("liveAutoReactTask".to_string(), json!({"id": "w4k2"})), ("liveLiftPause".to_string(), lifted)].into_iter().collect();
            let output = output(runtime.block_on(engine.run(req, Box::new(FakeHost { answers, sent: sent.clone() }))));
            let sent = sent.lock().unwrap().clone();
            (output, sent)
        };
        let paused = json!({"stopped": [SLUG], "swept": [SLUG], "orphaned": [], "yielded": [], "stopGenerations": {SLUG: 1}, "resumeSight": {"slug": SLUG, "generation": 1}, "disarmed": false});
        let (open, sent) = resume(paused.clone(), json!("lifted"));
        assert!(
            open.content.starts_with(&format!("Auto-replies resumed on {URL} \u{2014} the watch stayed connected, so they are back now: comments sent to Claude since the interrupt are answered in this pass")),
            "{}",
            open.content
        );
        assert!(sent.iter().all(|(call, _)| call != "liveSubscribe"), "the running watch is kept: {sent:?}");
        let (connecting, _) = resume(paused, json!("cleared"));
        assert!(connecting.content.starts_with(&format!("Auto-replies resumed on {URL} \u{2014} the watch was still connecting, so the pause is lifted now")), "{}", connecting.content);
        let (unpaused, _) = resume(json!({"stopped": [], "swept": [], "orphaned": [], "yielded": [], "disarmed": false}), json!("lifted"));
        assert!(unpaused.content.starts_with(&format!("Auto-replies were NOT resumed: no auto-reply stop is recorded for {URL} in this session")), "{}", unpaused.content);
        let (stale, _) = resume(json!({"stopped": [SLUG], "swept": [SLUG], "stopGenerations": {SLUG: 2}, "resumeSight": {"slug": SLUG, "generation": 1}}), json!("lifted"));
        assert!(stale.content.starts_with("Auto-replies were NOT resumed: the approval did not cover the stop that is now recorded"), "{}", stale.content);
        let (disarmed, _) = resume(json!({"stopped": [SLUG], "swept": [SLUG], "disarmed": true}), json!("lifted"));
        assert!(disarmed.content.starts_with("Auto-replies were NOT resumed: they are disarmed for the whole session"), "{}", disarmed.content);
    }

    #[test]
    fn artifact_delete_needs_the_confirmed_pin_and_reports_the_delete() {
        let engine = Engine::start();
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let delete = |facts: &CallFacts, answers: HashMap<String, Value>| {
            let sent = Arc::new(Mutex::new(Vec::new()));
            let mut req = request(&json!({"action": "delete", "url": URL}), facts);
            req["schema"]["shape"]["action"]["options"] = json!(["publish", "delete"]);
            let output = output(runtime.block_on(engine.run(req, Box::new(FakeHost { answers, sent: sent.clone() }))));
            let sent = sent.lock().unwrap().clone();
            (output, sent)
        };
        let (unconfirmed, sent) = delete(&facts(), HashMap::new());
        assert!(sent.is_empty());
        assert_eq!(unconfirmed.content, "This delete was not confirmed by the user, so nothing was deleted; retry so the confirmation is shown.");
        let mut confirmed = facts();
        confirmed.markers = json!({super::super::artifact_consent::DELETE_PIN: {"slug": SLUG}});
        let (output, sent) = delete(&confirmed, [(format!("DELETE /api/frame/{SLUG}"), ok(204, json!("")))].into_iter().collect());
        assert_eq!(sent[0].0, format!("DELETE /api/frame/{SLUG}"));
        assert!(output.content.starts_with(&format!("Artifact deleted: {URL}. Its link no longer works for anyone")), "{}", output.content);
        assert_eq!(output.result.unwrap(), json!({"artifact_delete": {"url": URL, "deleted": true}}));
    }

    #[test]
    fn artifact_list_files_reads_the_boot_and_the_file_list() {
        let engine = Engine::start();
        let boot = ok(200, json!({"ver": "v1abc", "assetToken": "tok", "perm": {"role": "owner", "mode": "owner"}, "outsideWriter": false}));
        let list = json!({"ver": "v1abc", "files": {"data/x.json": {"contentType": "application/json", "size": 7, "sha256": "b".repeat(64)}}});
        let content = format!("CONTENT https://{SLUG}.frame.claudeusercontent.com/_f/v1abc/_files.json?__frame_t=tok");
        let body = json!({"status": 200, "headers": {"content-type": "application/json"}, "body64": base64::Engine::encode(&base64::engine::general_purpose::STANDARD, list.to_string())});
        let (output, sent) = run(&engine, json!({"action": "list_files", "url": URL}), &[(&format!("GET /api/frame/{SLUG}?via=model_read&bk=probe"), boot), (&content, body)]);
        assert_eq!(sent[0].0, format!("GET /api/frame/{SLUG}?via=model_read&bk=probe"));
        assert!(!output.is_error, "{}", output.content);
        assert!(output.content.contains("1 file by path"), "{}", output.content);
        assert!(output.content.contains("- \"data/x.json\"  application/json  7 bytes"), "{}", output.content);
        assert_eq!(output.result.unwrap()["file_list"]["owned"], json!(true));
    }

    #[test]
    fn reading_an_uploads_page_address_says_to_read_it_by_id() {
        let engine = Engine::start();
        let path = format!("_blob/{}", "a".repeat(32));
        let (output, _) = run(&engine, json!({"action": "read_file", "url": URL, "path": path}), &[]);
        assert!(output.is_error, "{}", output.content);
        assert!(
            output.content.contains(&format!("path \"{path}\" is the address of an uploaded asset, not a published file. An asset is read one per call by its 32-character id, the part after \"_blob/\": action \"read_asset\" with the id as `asset_id`")),
            "{}",
            output.content
        );
    }

    #[test]
    fn a_listing_refuses_keys_it_does_not_take() {
        let engine = Engine::start();
        let (output, sent) = run(&engine, json!({"action": "list_files", "url": URL, "prompt": "p", "limit": 3, "label": "l"}), &[]);
        assert!(sent.is_empty(), "{sent:?}");
        assert!(output.content.contains("action \"list_files\" takes only `url` \u{2014} remove prompt, limit, label."), "{}", output.content);
    }

    #[test]
    fn list_assets_posts_to_the_asset_store() {
        let engine = Engine::start();
        let listing = json!({"assets": [], "usage": {"files": 0, "bytes": 0, "max_files": 100, "max_bytes": 1000}});
        let route = format!("POST /api/frame/blob/{SLUG}/agent-list");
        let (output, sent) = run(&engine, json!({"action": "list_assets", "url": URL}), &[(&route, ok(200, listing))]);
        assert!(sent.iter().any(|(key, _)| *key == route), "{sent:?}");
        assert!(!output.content.contains("is not available in this session"), "{}", output.content);
    }

    #[test]
    fn artifact_database_verbs_post_to_the_store() {
        let engine = Engine::start();
        let (missing, _) = run(&engine, json!({"action": "read_db", "url": URL}), &[]);
        assert!(missing.content.contains("db_op and collection required for action"), "{}", missing.content);
        let (read, sent) = run(&engine, json!({"action": "read_db", "url": URL, "db_op": "get", "collection": "c", "doc_id": "d"}), &[]);
        assert_eq!(sent[0], ("POST /api/frame/db/agent".to_string(), json!({"slug": SLUG, "verb": "get", "args": {"path": "c/d"}})));
        assert!(read.content.starts_with("db read failed (invalid_argument): no such artifact, collection, or document"), "{}", read.content);
        let (write, sent) = run(&engine, json!({"action": "write_db", "url": URL, "db_op": "set", "collection": "c", "doc_id": "d", "data": {"a": 1}}), &[]);
        assert_eq!(sent[0], ("POST /api/frame/db/agent".to_string(), json!({"slug": SLUG, "verb": "set", "args": {"path": "c/d", "data": {"a": 1}, "replace": true}, "entrypoint": "cli"})));
        assert!(write.content.starts_with("db write failed (invalid_argument)"), "{}", write.content);
    }

    #[test]
    fn database_writes_say_why_the_store_refused_them() {
        let engine = Engine::start();
        let update = json!({"action": "write_db", "url": URL, "db_op": "update", "collection": "c", "doc_id": "d", "data": {"a": 1}});
        let (missing, sent) = run(&engine, update.clone(), &[("POST /api/frame/db/agent", ok(404, json!({"error": {"code": "not-found"}})))]);
        assert_eq!(sent[0].1["verb"], json!("update"));
        assert!(missing.is_error, "{}", missing.content);
        assert!(missing.content.contains("no such artifact, collection, or document \u{2014} the artifact's database refused this update. Most often there is no document at its path; otherwise the database's access rules or your access level do not let you write it. This write was not applied. update only changes an existing document."), "{}", missing.content);
        let (refused, _) = run(&engine, update, &[("POST /api/frame/db/agent", ok(429, json!({"error": {"code": "resource-exhausted", "kind": "refused_writes"}})))]);
        assert!(refused.is_error, "{}", refused.content);
        assert!(refused.content.contains("the server refused this operation on this path earlier (a missing document, a path you may not write, or an invalid argument), and after repeated refused writes to this artifact it is briefly turning away repeats of it, whatever data they carry; this write was not applied. Do not resend it unchanged now"), "{}", refused.content);
    }
}
