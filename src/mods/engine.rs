use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::path::{Component, Path, PathBuf};
use std::rc::Rc;
use std::task::{Context as TaskContext, Poll};
use std::time::{Duration, Instant};

use boa_engine::builtins::promise::{PromiseState, ResolvingFunctions};
use boa_engine::job::{Job, JobExecutor};
use boa_engine::module::{ModuleLoader, ModuleRequest, Referrer};
use boa_engine::object::builtins::{JsFunction, JsPromise};
use boa_engine::property::Attribute;
use boa_engine::realm::Realm;
use boa_engine::{js_string, Context, JsArgs, JsError, JsNativeError, JsResult, JsString, JsValue, Module, NativeFunction, Source};
use serde_json::{json, Value};

const JSX_RUNTIME: &str = include_str!("jsx.js");

#[path = "client.rs"]
pub(crate) mod client;

#[path = "plugin_test.rs"]
pub(crate) mod plugin_test;

pub(crate) type Answer = Result<Option<Value>, String>;

pub(crate) trait Host: Send + Sync + 'static {
    fn op(&self, plugin: &str, op: &str, args: Value) -> Answer;
    fn op_async(&self, plugin: &str, op: &str, args: Value, done: Box<dyn FnOnce(Answer) + Send>);
    fn hook_failed(&self, report: Value);
}

#[derive(Clone, Debug)]
pub(crate) struct ModuleArgs {
    pub name: String,
    pub root: PathBuf,
    pub tier: String,
    pub environment_id: u64,
    pub entry: String,
    pub files: Vec<PathBuf>,
    pub options: Value,
    pub plugin_id: String,
    pub is_official: bool,
}

#[derive(Debug)]
pub(crate) enum Step {
    Core { call: u64, input: Value },
    Done(Result<Value, String>),
}

pub(crate) enum ToWorker {
    Load { module: ModuleArgs, reply: tokio::sync::oneshot::Sender<Result<Vec<String>, String>> },
    Build { names: Vec<String>, reply: tokio::sync::oneshot::Sender<Result<Value, String>> },
    Dispatch { id: u64, event: String, input: Value, origin: Option<Value>, only: Option<Vec<String>>, steps: tokio::sync::mpsc::UnboundedSender<Step> },
    Reply { call: u64, result: Result<Value, String> },
    Hooks { event: String, input: Value, only: Option<Vec<String>>, reply: tokio::sync::oneshot::Sender<bool> },
    Unload { name: String, reply: tokio::sync::oneshot::Sender<bool> },
    Hooked { event: String, reply: tokio::sync::oneshot::Sender<Vec<String>> },
    OpDone { call: u64, answer: Answer },
    Stop,
}

#[derive(Default)]
struct Queue(RefCell<VecDeque<Job>>);
impl JobExecutor for Queue {
    fn enqueue_job(self: Rc<Self>, job: Job, _: &mut Context) {
        self.0.borrow_mut().push_back(job);
    }
    fn run_jobs(self: Rc<Self>, _: &mut Context) -> JsResult<()> {
        Ok(())
    }
}

#[derive(Default)]
struct Loader {
    files: RefCell<HashMap<PathBuf, Module>>,
    packages: RefCell<Vec<(PathBuf, Module)>>,
}

pub(super) fn lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn candidates(base: &Path) -> Vec<PathBuf> {
    let text = base.to_string_lossy().to_string();
    let mut out = vec![base.to_path_buf()];
    for (from, to) in [(".js", ".ts"), (".js", ".tsx"), (".jsx", ".tsx"), (".mjs", ".mts"), (".cjs", ".cts")] {
        if let Some(stem) = text.strip_suffix(from) {
            out.push(PathBuf::from(format!("{stem}{to}")));
        }
    }
    for extension in crate::hooks_module_scan::CODE_EXTENSIONS {
        out.push(PathBuf::from(format!("{text}{extension}")));
        out.push(base.join(format!("index{extension}")));
    }
    out
}

impl ModuleLoader for Loader {
    async fn load_imported_module(self: Rc<Self>, referrer: Referrer, request: ModuleRequest, _: &RefCell<&mut Context>) -> JsResult<Module> {
        let specifier = request.specifier().to_std_string_escaped();
        let from = referrer.path().map(Path::to_path_buf).unwrap_or_default();
        if specifier == crate::hooks_module_scan::ALLOWED_PACKAGE {
            let packages = self.packages.borrow();
            let found = packages.iter().filter(|(root, _)| from.starts_with(root)).max_by_key(|(root, _)| root.as_os_str().len());
            return found.map(|(_, module)| module.clone())
                .ok_or_else(|| JsNativeError::typ().with_message(format!("cannot import \"{specifier}\"")).into());
        }
        let base = lexical(&from.parent().unwrap_or(Path::new("/")).join(&specifier));
        let files = self.files.borrow();
        candidates(&base).iter().find_map(|candidate| files.get(candidate).cloned())
            .ok_or_else(|| JsNativeError::typ().with_message(format!("cannot import \"{specifier}\" (from {})", from.display())).into())
    }
}

struct Pending {
    promise: JsPromise,
    then: Then,
}
enum Then {
    Load(tokio::sync::oneshot::Sender<Result<Vec<String>, String>>),
    Build(tokio::sync::oneshot::Sender<Result<Value, String>>),
    Dispatch(u64),
}

struct State {
    host: std::sync::Arc<dyn Host>,
    inbox: std::sync::mpsc::Sender<ToWorker>,
    started: Instant,
    next_call: u64,
    cores: HashMap<u64, ResolvingFunctions>,
    ops: HashMap<u64, ResolvingFunctions>,
    steps: HashMap<u64, tokio::sync::mpsc::UnboundedSender<Step>>,
    sleeps: Vec<(Instant, ResolvingFunctions)>,
}
fn state(context: &Context) -> Rc<RefCell<State>> {
    context.get_data::<Rc<RefCell<State>>>().expect("mods state").clone()
}

fn text(args: &[JsValue], index: usize, context: &mut Context) -> JsResult<String> {
    Ok(args.get_or_undefined(index).to_string(context)?.to_std_string_lossy())
}
fn normalize_json_numbers(value: Value) -> Value {
    match value {
        Value::Number(number) => {
            if let Some(f) = number.as_f64() {
                if f.is_finite() && f.fract() == 0.0 && !(f == 0.0 && f.is_sign_negative()) {
                    if f >= 0.0 && f <= u64::MAX as f64 && (f as u64) as f64 == f {
                        return Value::Number((f as u64).into());
                    }
                    if f >= i64::MIN as f64 && f <= i64::MAX as f64 && (f as i64) as f64 == f {
                        return Value::Number((f as i64).into());
                    }
                }
            }
            Value::Number(number)
        }
        Value::Array(items) => Value::Array(items.into_iter().map(normalize_json_numbers).collect()),
        Value::Object(map) => Value::Object(map.into_iter().map(|(k, v)| (k, normalize_json_numbers(v))).collect()),
        other => other,
    }
}
fn json_of(value: &JsValue, context: &mut Context) -> Value {
    normalize_json_numbers(value.to_json(context).ok().flatten().unwrap_or(Value::Null))
}
fn reason(value: &JsValue, context: &mut Context) -> String {
    if let Some(object) = value.as_object() {
        if let Ok(message) = object.get(js_string!("message"), context) {
            if let Some(message) = message.as_string() {
                return message.to_std_string_lossy();
            }
        }
    }
    value.to_string(context).map(|text| text.to_std_string_lossy()).unwrap_or_else(|_| "a value with no text".into())
}
fn error_text(error: &JsError, context: &mut Context) -> String {
    match error.clone().into_opaque(context) {
        Ok(value) => reason(&value, context),
        Err(_) => error.to_string(),
    }
}

fn native_log(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let level = text(args, 0, context)?;
    let line = text(args, 1, context)?;
    match level.as_str() {
        "error" => crate::skills::debug_log_at("ERROR", &line),
        "warn" => crate::skills::debug_log_at("WARN", &line),
        _ => crate::skills::debug_log_line(&line),
    }
    Ok(JsValue::undefined())
}
fn native_hook_failed(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let report = json_of(args.get_or_undefined(0), context);
    let host = state(context).borrow().host.clone();
    host.hook_failed(report);
    Ok(JsValue::undefined())
}
fn native_hook_noted(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let id = args.get_or_undefined(0).to_string(context)?.to_std_string_escaped();
    super::note_withheld(&id);
    Ok(JsValue::undefined())
}
fn native_marks_read(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let names: Vec<String> = serde_json::from_value(json_of(args.get_or_undefined(0), context)).unwrap_or_default();
    crate::agent_summary::markers::note_mods_read_named(&names);
    Ok(JsValue::undefined())
}
fn native_now(_: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let started = state(context).borrow().started;
    Ok(JsValue::from(started.elapsed().as_secs_f64() * 1000.0))
}
fn native_sleep(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let ms = args.get_or_undefined(0).to_number(context)?;
    let ms = if ms.is_finite() { ms.clamp(0.0, 2_147_483_647.0) } else { 0.0 };
    let (promise, resolvers) = JsPromise::new_pending(context);
    state(context).borrow_mut().sleeps.push((Instant::now() + Duration::from_millis(ms as u64), resolvers));
    Ok(promise.into())
}
fn native_core(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let id = args.get_or_undefined(0).to_number(context)? as u64;
    let input = json_of(args.get_or_undefined(1), context);
    let (promise, resolvers) = JsPromise::new_pending(context);
    let shared = state(context);
    let mut state = shared.borrow_mut();
    let call = state.next_call;
    state.next_call += 1;
    let sent = state.steps.get(&id).is_some_and(|steps| steps.send(Step::Core { call, input }).is_ok());
    if !sent {
        drop(state);
        let error = JsNativeError::error().with_message("the host left the dispatch").into_opaque(context);
        resolvers.reject.call(&JsValue::undefined(), &[error.into()], context)?;
        return Ok(promise.into());
    }
    state.cores.insert(call, resolvers);
    Ok(promise.into())
}
fn outcome(answer: Answer) -> Value {
    match answer {
        Ok(Some(value)) => {
            crate::agent_summary::markers::mods_read_in(&value);
            json!({ "value": value })
        }
        Ok(None) => json!({}),
        Err(error) => {
            crate::agent_summary::markers::mods_read_in(&json!(error));
            json!({ "error": error })
        }
    }
}
fn native_op(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let plugin = text(args, 0, context)?;
    let op = text(args, 1, context)?;
    let input = json_of(args.get_or_undefined(2), context);
    let host = state(context).borrow().host.clone();
    JsValue::from_json(&outcome(host.op(&plugin, &op, input)), context)
}
fn native_op_async(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let plugin = text(args, 0, context)?;
    let op = text(args, 1, context)?;
    let input = json_of(args.get_or_undefined(2), context);
    let (promise, resolvers) = JsPromise::new_pending(context);
    let shared = state(context);
    let (host, inbox, call) = {
        let mut state = shared.borrow_mut();
        let call = state.next_call;
        state.next_call += 1;
        state.ops.insert(call, resolvers);
        (state.host.clone(), state.inbox.clone(), call)
    };
    host.op_async(&plugin, &op, input, Box::new(move |answer| {
        let _ = inbox.send(ToWorker::OpDone { call, answer });
    }));
    Ok(promise.into())
}

fn install_jsx(context: &mut Context, h: &JsValue, fragment: &JsValue) -> JsResult<()> {
    let kept = Attribute::WRITABLE | Attribute::CONFIGURABLE;
    context.register_global_property(js_string!("h"), h.clone(), kept)?;
    context.register_global_property(js_string!("Fragment"), fragment.clone(), kept)
}

pub(crate) struct Worker {
    context: Context,
    queue: Rc<Queue>,
    loader: Rc<Loader>,
    state: Rc<RefCell<State>>,
    dispatch: JsFunction,
    load: JsFunction,
    build: JsFunction,
    hooks: JsFunction,
    hooked: JsFunction,
    unload: JsFunction,
    jsx: (JsValue, JsValue),
    pending: Vec<Pending>,
}

impl Worker {
    pub(crate) fn new(host: std::sync::Arc<dyn Host>, inbox: std::sync::mpsc::Sender<ToWorker>) -> Result<Self, String> {
        let queue = Rc::new(Queue::default());
        let loader = Rc::new(Loader::default());
        let mut context = Context::builder().job_executor(queue.clone()).module_loader(loader.clone()).build()
            .map_err(|error| error.to_string())?;
        context.runtime_limits_mut().set_recursion_limit(512);
        let state = Rc::new(RefCell::new(State {
            host,
            inbox,
            started: Instant::now(),
            next_call: 1,
            cores: HashMap::new(),
            ops: HashMap::new(),
            steps: HashMap::new(),
            sleeps: Vec::new(),
        }));
        context.insert_data(state.clone());
        let fail = |error: JsError| error.to_string();
        for (name, arity, function) in [
            ("__log", 2, native_log as boa_engine::native_function::NativeFunctionPointer),
            ("__hookFailed", 1, native_hook_failed),
            ("__hookNoted", 1, native_hook_noted),
            ("__marksRead", 1, native_marks_read),
            ("__now", 0, native_now),
            ("__sleep", 1, native_sleep),
            ("__core", 2, native_core),
            ("__op", 3, native_op),
            ("__opAsync", 3, native_op_async),
        ] {
            context.register_global_builtin_callable(JsString::from(name), arity, NativeFunction::from_fn_ptr(function)).map_err(fail)?;
        }
        let classic = JsValue::from_json(&json!(crate::plugin_hooks::EVENTS.to_vec()), &mut context).map_err(fail)?;
        context.register_global_property(js_string!("__classicEvents"), classic, Attribute::all()).map_err(fail)?;
        for (name, events) in [("__callEvents", &super::CALL_EVENTS[..]), ("__hookEvents", &super::HOOK_EVENTS[..])] {
            let events = JsValue::from_json(&json!(events), &mut context).map_err(fail)?;
            context.register_global_property(JsString::from(name), events, Attribute::all()).map_err(fail)?;
        }
        let runtime = context.eval(Source::from_bytes(JSX_RUNTIME)).map_err(fail)?;
        let jsx = {
            let table = runtime.as_object().ok_or("the JSX runtime made no table")?;
            let h = table.get(js_string!("h"), &mut context).map_err(fail)?;
            let fragment = table.get(js_string!("Fragment"), &mut context).map_err(fail)?;
            (h, fragment)
        };
        context.register_global_property(js_string!("__jsx"), runtime, Attribute::all()).map_err(fail)?;
        context.eval(Source::from_bytes(crate::bundled_assets::MODS_PRELUDE.text())).map_err(fail)?;
        // `__engine` is a frozen object: read its methods.
        let object = context.global_object().get(js_string!("__engine"), &mut context).map_err(fail)?;
        let object = object.as_object().ok_or("the engine prelude did not define __engine")?;
        let method = |name: &str, context: &mut Context| -> Result<JsFunction, String> {
            object.get(JsString::from(name), context).ok()
                .and_then(|value| value.as_object().and_then(JsFunction::from_object))
                .ok_or_else(|| format!("the engine prelude has no {name}"))
        };
        let dispatch = method("dispatch", &mut context)?;
        let load = method("load", &mut context)?;
        let build = method("build", &mut context)?;
        let hooks = method("hooks", &mut context)?;
        let hooked = method("hooked", &mut context)?;
        let unload = method("unload", &mut context)?;
        Ok(Self { context, queue, loader, state, dispatch, load, build, hooks, hooked, unload, jsx, pending: Vec::new() })
    }

    fn start_build(&mut self, names: Vec<String>, reply: tokio::sync::oneshot::Sender<Result<Value, String>>) {
        let outcome = (|| -> JsResult<JsPromise> {
            let names = JsValue::from_json(&json!(names), &mut self.context)?;
            let made = self.build.call(&JsValue::undefined(), &[names], &mut self.context)?;
            let object = made.as_object().ok_or_else(|| JsNativeError::typ().with_message("build made no promise"))?;
            JsPromise::from_object(object)
        })();
        match outcome {
            Ok(promise) => self.pending.push(Pending { promise, then: Then::Build(reply) }),
            Err(error) => {
                let _ = reply.send(Err(error_text(&error, &mut self.context)));
            }
        }
    }

    fn start_load(&mut self, module: ModuleArgs, reply: tokio::sync::oneshot::Sender<Result<Vec<String>, String>>) {
        match self.parse_module(&module) {
            Ok(promise) => self.pending.push(Pending { promise, then: Then::Load(reply) }),
            Err(error) => {
                let _ = reply.send(Err(error));
            }
        }
    }

    fn parse_module(&mut self, module: &ModuleArgs) -> Result<JsPromise, String> {
        let realm = self.context.create_realm().map_err(|error| error.to_string())?;
        let engine_realm = self.context.enter_realm(realm.clone());
        let installed = install_jsx(&mut self.context, &self.jsx.0, &self.jsx.1);
        let package = Module::parse(Source::from_bytes(crate::mods::transform::CLAUDE_CODE_MODULE), Some(realm.clone()), &mut self.context);
        let parsed = installed.map_err(|error| error.to_string()).and_then(|()| package.map_err(|error| error.to_string()))
            .and_then(|package| {
                self.loader.packages.borrow_mut().push((module.root.clone(), package));
                self.parse_files(module, &realm)
            });
        self.context.enter_realm(engine_realm);
        let entry = parsed?;
        let evaluated = entry.load_link_evaluate(&mut self.context);
        let (namespace_ready, resolvers) = JsPromise::new_pending(&mut self.context);
        // Once the entry evaluated, hand its namespace to `load`.
        let args = json!({
            "name": module.name,
            "root": module.root.to_string_lossy(),
            "tier": module.tier,
            "environmentId": module.environment_id,
            "entry": module.entry,
            "options": module.options,
            "pluginId": module.plugin_id,
            "isOfficial": module.is_official,
        });
        let args = JsValue::from_json(&args, &mut self.context).map_err(|error| error.to_string())?;
        let load = self.load.clone();
        let on_done = NativeFunction::from_copy_closure_with_captures(
            |_, _, (entry, load, args, resolve), context| {
                let namespace = entry.namespace(context);
                let made = load.call(&JsValue::undefined(), &[args.clone(), namespace.into()], context)?;
                resolve.call(&JsValue::undefined(), &[made], context)?;
                Ok(JsValue::undefined())
            },
            (entry, load, args, resolvers.resolve.clone()),
        ).to_js_function(self.context.realm());
        let on_fail = NativeFunction::from_copy_closure_with_captures(
            |_, args, reject, context| {
                reject.call(&JsValue::undefined(), &[args.get_or_undefined(0).clone()], context)?;
                Ok(JsValue::undefined())
            },
            resolvers.reject.clone(),
        ).to_js_function(self.context.realm());
        evaluated.then(Some(on_done), Some(on_fail), &mut self.context).map_err(|error| error.to_string())?;
        Ok(namespace_ready)
    }

    fn parse_files(&mut self, module: &ModuleArgs, realm: &Realm) -> Result<Module, String> {
        let mut entry = None;
        for path in &module.files {
            let source = std::fs::read_to_string(path).map_err(|error| format!("{}: {error}", path.display()))?;
            let compiled = crate::hooks_module_depth::compiled(&module.name, path, &source)?;
            let parsed = Module::parse(Source::from_bytes(compiled.as_bytes()).with_path(path), Some(realm.clone()), &mut self.context)
                .map_err(|error| format!("{}: {}", path.display(), error_text(&error, &mut self.context)))?;
            self.loader.files.borrow_mut().insert(path.clone(), parsed.clone());
            entry.get_or_insert(parsed);
        }
        entry.ok_or_else(|| format!("{}: no file to load", module.entry))
    }

    fn start_dispatch(&mut self, id: u64, event: &str, input: Value, origin: Option<Value>, only: Option<Vec<String>>, steps: tokio::sync::mpsc::UnboundedSender<Step>) {
        // The chain may reach core before the dispatch call returns (a
        // `turn.step` hook's `next(e)` asks for the request at once), so the
        // way back to the host is open first.
        self.state.borrow_mut().steps.insert(id, steps);
        let outcome = (|| -> JsResult<JsPromise> {
            let input = JsValue::from_json(&input, &mut self.context)?;
            let origin = match origin {
                Some(origin) => JsValue::from_json(&origin, &mut self.context)?,
                None => JsValue::undefined(),
            };
            let only = match only {
                Some(names) => JsValue::from_json(&json!(names), &mut self.context)?,
                None => JsValue::undefined(),
            };
            let made = self.dispatch.call(&JsValue::undefined(), &[JsValue::from(id as f64), JsString::from(event).into(), input, origin, only], &mut self.context)?;
            let object = made.as_object().ok_or_else(|| JsNativeError::typ().with_message("dispatch made no promise"))?;
            JsPromise::from_object(object)
        })();
        match outcome {
            Ok(promise) => self.pending.push(Pending { promise, then: Then::Dispatch(id) }),
            Err(error) => {
                let text = error_text(&error, &mut self.context);
                if let Some(steps) = self.state.borrow_mut().steps.remove(&id) {
                    let _ = steps.send(Step::Done(Err(text)));
                }
            }
        }
    }

    fn hooks(&mut self, event: &str, input: Value, only: Option<Vec<String>>) -> bool {
        let Ok(input) = JsValue::from_json(&input, &mut self.context) else { return false };
        let only = only.and_then(|names| JsValue::from_json(&json!(names), &mut self.context).ok()).unwrap_or_else(JsValue::undefined);
        self.hooks.call(&JsValue::undefined(), &[JsString::from(event).into(), input, only], &mut self.context)
            .is_ok_and(|made| made.to_boolean())
    }

    fn unload(&mut self, name: &str) -> bool {
        self.unload.call(&JsValue::undefined(), &[JsString::from(name).into()], &mut self.context)
            .is_ok_and(|made| made.to_boolean())
    }

    fn hooked(&mut self, event: &str) -> Vec<String> {
        self.hooked.call(&JsValue::undefined(), &[JsString::from(event).into()], &mut self.context).ok()
            .and_then(|made| serde_json::from_value(json_of(&made, &mut self.context)).ok())
            .unwrap_or_default()
    }

    fn op_done(&mut self, call: u64, answer: Answer) {
        let Some(resolvers) = self.state.borrow_mut().ops.remove(&call) else { return };
        if let Ok(made) = JsValue::from_json(&outcome(answer), &mut self.context) {
            let _ = resolvers.resolve.call(&JsValue::undefined(), &[made], &mut self.context);
        }
    }

    fn reply(&mut self, call: u64, result: Result<Value, String>) {
        let Some(resolvers) = self.state.borrow_mut().cores.remove(&call) else { return };
        let context = &mut self.context;
        let _ = match result {
            Ok(value) => match JsValue::from_json(&value, context) {
                Ok(value) => resolvers.resolve.call(&JsValue::undefined(), &[value], context),
                Err(error) => {
                    let error = error.into_opaque(context).unwrap_or_else(|_| JsValue::undefined());
                    resolvers.reject.call(&JsValue::undefined(), &[error], context)
                }
            },
            Err(text) => {
                let error = JsNativeError::error().with_message(text).into_opaque(context);
                resolvers.reject.call(&JsValue::undefined(), &[error.into()], context)
            }
        };
    }

    pub(crate) fn handle(&mut self, message: ToWorker) -> bool {
        match message {
            ToWorker::Load { module, reply } => self.start_load(module, reply),
            ToWorker::Build { names, reply } => self.start_build(names, reply),
            ToWorker::Dispatch { id, event, input, origin, only, steps } => self.start_dispatch(id, &event, input, origin, only, steps),
            ToWorker::Reply { call, result } => self.reply(call, result),
            ToWorker::Hooks { event, input, only, reply } => {
                let _ = reply.send(self.hooks(&event, input, only));
            }
            ToWorker::Unload { name, reply } => {
                let _ = reply.send(self.unload(&name));
            }
            ToWorker::Hooked { event, reply } => {
                let _ = reply.send(self.hooked(&event));
            }
            ToWorker::OpDone { call, answer } => self.op_done(call, answer),
            ToWorker::Stop => return false,
        }
        true
    }

    pub(crate) fn turn(&mut self) -> Option<Instant> {
        for _ in 0..64 {
            let mut worked = false;
            let due: Vec<ResolvingFunctions> = {
                let mut state = self.state.borrow_mut();
                let now = Instant::now();
                let (due, kept): (Vec<_>, Vec<_>) = std::mem::take(&mut state.sleeps).into_iter().partition(|(at, _)| *at <= now);
                state.sleeps = kept;
                due.into_iter().map(|(_, resolvers)| resolvers).collect()
            };
            for resolvers in due {
                worked = true;
                let _ = resolvers.resolve.call(&JsValue::undefined(), &[], &mut self.context);
            }
            loop {
                let job = self.queue.0.borrow_mut().pop_front();
                let Some(job) = job else { break };
                worked = true;
                match job {
                    Job::PromiseJob(job) => {
                        let _ = job.call(&mut self.context);
                    }
                    Job::GenericJob(job) => {
                        let _ = job.call(&mut self.context);
                    }
                    Job::AsyncJob(job) => {
                        // The loader answers at once, so the job is ready on
                        // its first poll; it borrows the context only then.
                        let cell = RefCell::new(&mut self.context);
                        let mut future = std::pin::pin!(job.call(&cell));
                        let mut task = TaskContext::from_waker(futures_util::task::noop_waker_ref());
                        if let Poll::Ready(result) = future.as_mut().poll(&mut task) {
                            let _ = result;
                        }
                    }
                    _ => {}
                }
            }
            worked |= self.settle();
            if !worked {
                break;
            }
        }
        self.state.borrow().sleeps.iter().map(|(at, _)| *at).min()
    }

    fn settle(&mut self) -> bool {
        let mut settled = false;
        let mut index = 0;
        while index < self.pending.len() {
            let state = self.pending[index].promise.state();
            let outcome = match state {
                PromiseState::Pending => {
                    index += 1;
                    continue;
                }
                PromiseState::Fulfilled(value) => Ok(value),
                PromiseState::Rejected(value) => Err(value),
            };
            settled = true;
            let Pending { then, .. } = self.pending.swap_remove(index);
            match then {
                Then::Load(reply) => {
                    let made = match outcome {
                        Ok(value) => Ok(serde_json::from_value::<Vec<String>>(json_of(&value, &mut self.context)).unwrap_or_default()),
                        Err(value) => Err(reason(&value, &mut self.context)),
                    };
                    let _ = reply.send(made);
                }
                Then::Build(reply) => {
                    let made = match outcome {
                        Ok(value) => Ok(json_of(&value, &mut self.context)),
                        Err(value) => Err(reason(&value, &mut self.context)),
                    };
                    let _ = reply.send(made);
                }
                Then::Dispatch(id) => {
                    let made = match outcome {
                        Ok(value) => Ok(json_of(&value, &mut self.context)),
                        Err(value) => Err(reason(&value, &mut self.context)),
                    };
                    if let Some(steps) = self.state.borrow_mut().steps.remove(&id) {
                        let _ = steps.send(Step::Done(made));
                    }
                }
            }
        }
        settled
    }
}

pub(crate) fn run(host: std::sync::Arc<dyn Host>, inbox: std::sync::mpsc::Receiver<ToWorker>, own: std::sync::mpsc::Sender<ToWorker>, ready: std::sync::mpsc::Sender<Result<(), String>>) {
    let mut worker = match Worker::new(host, own) {
        Ok(worker) => {
            let _ = ready.send(Ok(()));
            worker
        }
        Err(error) => {
            let _ = ready.send(Err(error));
            return;
        }
    };
    let mut next_due = None;
    loop {
        let wait = next_due.map_or(Duration::from_secs(3600), |at: Instant| at.saturating_duration_since(Instant::now()));
        match inbox.recv_timeout(wait) {
            Ok(message) => {
                if !worker.handle(message) {
                    return;
                }
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return,
        }
        while let Ok(message) = inbox.try_recv() {
            if !worker.handle(message) {
                return;
            }
        }
        next_due = worker.turn();
    }
}
