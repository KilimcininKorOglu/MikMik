use std::cell::RefCell;
use std::collections::HashMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::task::{Context as TaskContext, Poll};
use std::time::{Duration, Instant};

use boa_engine::builtins::promise::PromiseState;
use boa_engine::job::Job;
use boa_engine::module::{ModuleLoader, ModuleRequest, Referrer, SyntheticModuleInitializer};
use boa_engine::object::builtins::{JsFunction, JsPromise};
use boa_engine::object::ObjectInitializer;
use boa_engine::property::Attribute;
use boa_engine::realm::Realm;
use boa_engine::{js_string, Context, JsArgs, JsError, JsNativeError, JsObject, JsResult, JsString, JsValue, Module, NativeFunction, Source};
use serde_json::{json, Value};

use super::{candidates, error_text, install_jsx, json_of, lexical, reason, Queue, JSX_RUNTIME};

static KIT: &crate::bundled_assets::Packed = &crate::bundled_assets::KIT_MODULES;
const SECTION: &str = "//// ";
const KIT_ENTRY: &str = "index.js";
const KIT_ALIAS: &str = "@/src/plugins/functionHooks/plugin-test/testing";
const TESTING: &str = "claude-code/testing";
const TESTING_EXPORTS: [&str; 5] = ["describe", "expect", "mock", "test", "tier"];
const SETTLE_TICKS: usize = 3;
const REALM: &str = include_str!("plugin_test.js");

fn kit_sources() -> HashMap<String, String> {
    KIT.decode().split(&format!("\n{SECTION}"))
        .enumerate()
        .map(|(at, section)| if at == 0 { section.strip_prefix(SECTION).unwrap_or(section) } else { section })
        .map(|section| match section.split_once('\n') {
            Some((path, body)) => (path.to_string(), body.to_string()),
            None => (section.to_string(), String::new()),
        })
        .collect()
}

fn posix_normalize(path: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." if parts.last().is_some_and(|last| *last != "..") => {
                parts.pop();
            }
            other => parts.push(other),
        }
    }
    if parts.is_empty() { ".".to_string() } else { parts.join("/") }
}

fn posix_dirname(path: &str) -> &str {
    path.rfind('/').map_or(".", |at| &path[..at])
}

fn posix_join(base: &str, path: &str) -> String {
    posix_normalize(&format!("{base}/{path}"))
}

fn kit_resolve(specifier: &str, from: &str, has: impl Fn(&str) -> bool) -> Result<String, String> {
    let aliased = specifier == KIT_ALIAS || specifier.starts_with(&format!("{KIT_ALIAS}/"));
    let relative = specifier == "." || specifier.starts_with("./");
    if !aliased && !relative {
        return Err(format!("the kit's {from} imports {specifier}, which is outside the kit"));
    }
    let joined = if aliased { specifier.get(KIT_ALIAS.len() + 1..).unwrap_or_default().to_string() } else { posix_join(posix_dirname(from), specifier) };
    let base = posix_normalize(if joined.is_empty() { "." } else { &joined });
    [base.clone(), format!("{base}.js"), posix_join(&base, "index.js")]
        .into_iter()
        .find(|candidate| has(candidate))
        .ok_or_else(|| format!("the kit's {from} imports {specifier}, which is no module of it"))
}

struct TestLoader {
    plugin: String,
    kit: HashMap<String, String>,
    kit_modules: RefCell<HashMap<String, Module>>,
    testing: RefCell<Option<Module>>,
    files: RefCell<HashMap<PathBuf, Module>>,
    seated: RefCell<Vec<SeatModule>>,
}

struct SeatModule {
    realm: Realm,
    files: HashMap<PathBuf, Module>,
    package: Module,
}

impl TestLoader {
    fn kit_module(&self, path: &str, context: &mut Context) -> JsResult<Module> {
        if let Some(module) = self.kit_modules.borrow().get(path) {
            return Ok(module.clone());
        }
        let text = self.kit.get(path).cloned().unwrap_or_default();
        let named = PathBuf::from(format!("{TESTING}/{path}"));
        let module = Module::parse(Source::from_bytes(text.as_bytes()).with_path(&named), None, context)?;
        self.kit_modules.borrow_mut().insert(path.to_string(), module.clone());
        Ok(module)
    }

    fn file_module(&self, path: &Path, context: &mut Context) -> JsResult<Module> {
        if let Some(module) = self.files.borrow().get(path) {
            return Ok(module.clone());
        }
        let source = std::fs::read_to_string(path).map_err(|error| JsNativeError::error().with_message(format!("{}: {error}", path.display())))?;
        let compiled = crate::hooks_module_depth::compiled(&self.plugin, path, &source).map_err(|error| JsNativeError::syntax().with_message(error))?;
        let module = Module::parse(Source::from_bytes(compiled.as_bytes()).with_path(path), None, context)?;
        self.files.borrow_mut().insert(path.to_path_buf(), module.clone());
        Ok(module)
    }
}

impl ModuleLoader for TestLoader {
    async fn load_imported_module(self: Rc<Self>, referrer: Referrer, request: ModuleRequest, context: &RefCell<&mut Context>) -> JsResult<Module> {
        let specifier = request.specifier().to_std_string_escaped();
        let from = referrer.path().map(Path::to_path_buf).unwrap_or_default();
        if let Referrer::Module(module) = &referrer {
            let seated = self.seated.borrow();
            if let Some(seat) = seated.iter().find(|seat| seat.realm == *module.realm()) {
                if specifier == crate::hooks_module_scan::ALLOWED_PACKAGE {
                    return Ok(seat.package.clone());
                }
                let base = lexical(&from.parent().unwrap_or(Path::new("/")).join(&specifier));
                return candidates(&base).iter().find_map(|candidate| seat.files.get(candidate).cloned())
                    .ok_or_else(|| JsNativeError::typ().with_message(format!("cannot import \"{specifier}\" (from {})", from.display())).into());
            }
        }
        let from_text = from.to_string_lossy().replace('\\', "/");
        if let Some(kit_path) = from_text.strip_prefix(&format!("{TESTING}/")) {
            let found = kit_resolve(&specifier, kit_path, |candidate| self.kit.contains_key(candidate)).map_err(|text| JsNativeError::error().with_message(text))?;
            return self.kit_module(&found, &mut context.borrow_mut());
        }
        if specifier == TESTING {
            return self.testing.borrow().clone().ok_or_else(|| JsNativeError::error().with_message(format!("cannot import \"{specifier}\"")).into());
        }
        if !(specifier.starts_with("./") || specifier.starts_with("../")) {
            return Err(JsNativeError::typ().with_message(format!("cannot import \"{specifier}\" (from {})", from.display())).into());
        }
        let base = lexical(&from.parent().unwrap_or(Path::new("/")).join(&specifier));
        let found = candidates(&base).into_iter().find(|candidate| candidate.is_file())
            .ok_or_else(|| JsNativeError::typ().with_message(format!("cannot import \"{specifier}\" (from {})", from.display())))?;
        self.file_module(&found, &mut context.borrow_mut())
    }
}

struct Timer {
    id: u64,
    due: Instant,
    every: Option<Duration>,
    callback: JsFunction,
}

struct Clock {
    started: Instant,
    next: u64,
    timers: Vec<Timer>,
}

fn clock(context: &Context) -> Rc<RefCell<Clock>> {
    context.get_data::<Rc<RefCell<Clock>>>().expect("the test run's clock").clone()
}

fn native_now(_: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    Ok(JsValue::from(clock(context).borrow().started.elapsed().as_secs_f64() * 1000.0))
}

fn native_stderr(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    eprint!("{}", args.get_or_undefined(0).to_string(context)?.to_std_string_lossy());
    Ok(JsValue::undefined())
}

fn native_timer_set(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let callback = args.get_or_undefined(0).as_object().and_then(JsFunction::from_object)
        .ok_or_else(|| JsNativeError::typ().with_message("a timer takes a function"))?;
    let ms = args.get_or_undefined(1).to_number(context)?;
    let delay = Duration::from_millis(if ms.is_finite() && ms > 0.0 { ms as u64 } else { 0 });
    let repeats = args.get_or_undefined(2).to_boolean();
    let shared = clock(context);
    let mut clock = shared.borrow_mut();
    clock.next += 1;
    let id = clock.next;
    clock.timers.push(Timer { id, due: Instant::now() + delay, every: repeats.then_some(delay), callback });
    Ok(JsValue::from(id as f64))
}

fn native_timer_clear(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let id = args.get_or_undefined(0).to_number(context)? as u64;
    clock(context).borrow_mut().timers.retain(|timer| timer.id != id);
    Ok(JsValue::undefined())
}

const ENGINE_NATIVES: [&str; 9] = ["__log", "__hookFailed", "__hookNoted", "__marksRead", "__now", "__sleep", "__core", "__op", "__opAsync"];

fn native_engine_open(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let natives = args.get_or_undefined(0).as_object().ok_or_else(|| JsNativeError::typ().with_message("the seat's engine takes its natives"))?;
    let realm = context.create_realm()?;
    let test_realm = context.enter_realm(realm);
    let made = engine_realm(&natives, context);
    context.enter_realm(test_realm);
    let (engine, h, fragment) = made?;
    Ok(ObjectInitializer::new(context)
        .property(js_string!("engine"), engine, Attribute::all())
        .property(js_string!("h"), h, Attribute::all())
        .property(js_string!("Fragment"), fragment, Attribute::all())
        .build()
        .into())
}

fn engine_realm(natives: &JsObject, context: &mut Context) -> JsResult<(JsValue, JsValue, JsValue)> {
    for name in ENGINE_NATIVES {
        let value = natives.get(JsString::from(name), context)?;
        context.register_global_property(JsString::from(name), value, Attribute::all())?;
    }
    let classic = JsValue::from_json(&json!(crate::plugin_hooks::EVENTS.to_vec()), context)?;
    context.register_global_property(js_string!("__classicEvents"), classic, Attribute::all())?;
    for (name, events) in [("__callEvents", &super::super::CALL_EVENTS[..]), ("__hookEvents", &super::super::HOOK_EVENTS[..])] {
        let events = JsValue::from_json(&json!(events), context)?;
        context.register_global_property(JsString::from(name), events, Attribute::all())?;
    }
    let runtime = context.eval(Source::from_bytes(JSX_RUNTIME))?;
    let table = runtime.as_object().ok_or_else(|| JsNativeError::typ().with_message("the JSX runtime made no table"))?;
    let h = table.get(js_string!("h"), context)?;
    let fragment = table.get(js_string!("Fragment"), context)?;
    context.register_global_property(js_string!("__jsx"), runtime, Attribute::all())?;
    context.eval(Source::from_bytes(crate::bundled_assets::MODS_PRELUDE.text()))?;
    let engine = context.global_object().get(js_string!("__engine"), context)?;
    Ok((engine, h, fragment))
}

fn native_module_open(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let spec = json_of(args.get_or_undefined(0), context);
    let (h, fragment) = (args.get_or_undefined(1).clone(), args.get_or_undefined(2).clone());
    let fail = |text: String| JsError::from(JsNativeError::error().with_message(text));
    let name = spec.get("name").and_then(Value::as_str).unwrap_or_default().to_string();
    let sources: Vec<(PathBuf, String)> = match (spec.get("source").and_then(Value::as_str), spec.get("path").and_then(Value::as_str)) {
        (Some(source), Some(path)) => vec![(PathBuf::from(path), source.to_string())],
        _ => spec.get("files").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).map(PathBuf::from)
            .map(|path| std::fs::read_to_string(&path).map(|text| (path.clone(), text)).map_err(|error| format!("{}: {error}", path.display())))
            .collect::<Result<_, _>>()
            .map_err(fail)?,
    };
    let compiled = sources.into_iter()
        .map(|(path, source)| crate::hooks_module_depth::compiled(&name, &path, &source).map(|text| (path, text)))
        .collect::<Result<Vec<_>, _>>()
        .map_err(fail)?;
    let loader = context.get_data::<Rc<TestLoader>>().ok_or_else(|| JsNativeError::typ().with_message("the test run keeps no loader"))?.clone();
    let realm = context.create_realm()?;
    let test_realm = context.enter_realm(realm.clone());
    let parsed = seat_module(&realm, &h, &fragment, compiled, context);
    context.enter_realm(test_realm);
    let (entry, seated) = parsed.map_err(fail)?;
    loader.seated.borrow_mut().push(seated);
    let evaluated = entry.load_link_evaluate(context);
    let namespace = NativeFunction::from_copy_closure_with_captures(|_, _, entry: &Module, context| Ok(entry.namespace(context).into()), entry)
        .to_js_function(context.realm());
    Ok(evaluated.then(Some(namespace), None, context)?.into())
}

fn seat_module(realm: &Realm, h: &JsValue, fragment: &JsValue, files: Vec<(PathBuf, String)>, context: &mut Context) -> Result<(Module, SeatModule), String> {
    install_jsx(context, h, fragment).map_err(|error| error.to_string())?;
    let package = Module::parse(Source::from_bytes(crate::mods::transform::CLAUDE_CODE_MODULE), Some(realm.clone()), context).map_err(|error| error.to_string())?;
    let mut by_path = HashMap::new();
    let mut entry = None;
    for (path, text) in files {
        let module = Module::parse(Source::from_bytes(text.as_bytes()).with_path(&path), Some(realm.clone()), context)
            .map_err(|error| format!("{}: {}", path.display(), error_text(&error, context)))?;
        entry.get_or_insert_with(|| module.clone());
        by_path.insert(path, module);
    }
    let entry = entry.ok_or_else(|| "no file to load".to_string())?;
    Ok((entry, SeatModule { realm: realm.clone(), files: by_path, package }))
}

fn plugin_module(root: &Path) -> Value {
    let folder = root.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default();
    let read = |path: PathBuf| std::fs::read_to_string(path).ok().and_then(|text| serde_json::from_str::<Value>(text.trim_start_matches('\u{feff}')).ok());
    let manifest = read(root.join(".claude-plugin").join("plugin.json"));
    let name = manifest.as_ref().and_then(|manifest| manifest.get("name")).and_then(Value::as_str).filter(|name| !name.is_empty())
        .map_or_else(|| folder.clone(), str::to_string);
    let entry = read(root.join("hooks").join("hooks.json"))
        .and_then(|hooks| hooks.get("modules").and_then(Value::as_array).and_then(|modules| modules.first()).and_then(Value::as_str).map(str::to_string));
    let Some(entry) = entry else {
        return json!({ "error": format!("{}: no hooks module to load; hooks/hooks.json names none in \"modules\"", root.display()) });
    };
    match crate::hooks_module_scan::scan(&name, root, &entry) {
        Ok(scanned) => json!({ "name": name, "id": format!("{folder}@claude-plugin-test"), "entry": entry, "files": scanned.files }),
        Err(refusal) => {
            let detail = refusal.strip_prefix(&format!("{name}: ")).unwrap_or(&refusal).to_string();
            json!({ "error": format!("{name}: hooks module did not load: {detail}") })
        }
    }
}

fn native_plugin_module(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let root = args.get_or_undefined(0).to_string(context)?.to_std_string_lossy();
    JsValue::from_json(&plugin_module(Path::new(&root)), context)
}

struct Run {
    context: Context,
    queue: Rc<Queue>,
    clock: Rc<RefCell<Clock>>,
}

impl Run {
    fn jobs(&mut self) {
        loop {
            let job = self.queue.0.borrow_mut().pop_front();
            let Some(job) = job else { return };
            match job {
                Job::PromiseJob(job) => {
                    let _ = job.call(&mut self.context);
                }
                Job::GenericJob(job) => {
                    let _ = job.call(&mut self.context);
                }
                Job::AsyncJob(job) => {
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
    }

    fn fire_due(&mut self) -> bool {
        let now = Instant::now();
        let due: Vec<JsFunction> = {
            let mut clock = self.clock.borrow_mut();
            let mut fired = Vec::new();
            clock.timers.retain_mut(|timer| {
                if timer.due > now {
                    return true;
                }
                fired.push(timer.callback.clone());
                match timer.every {
                    Some(every) => {
                        timer.due = now + every;
                        true
                    }
                    None => false,
                }
            });
            fired
        };
        let fired = !due.is_empty();
        for callback in due {
            let _ = callback.call(&JsValue::undefined(), &[], &mut self.context);
            self.jobs();
        }
        fired
    }

    fn settle(&mut self, promise: &JsPromise) -> Option<Result<JsValue, JsValue>> {
        loop {
            self.jobs();
            match promise.state() {
                PromiseState::Fulfilled(value) => return Some(Ok(value)),
                PromiseState::Rejected(error) => return Some(Err(error)),
                PromiseState::Pending => {}
            }
            let next = self.clock.borrow().timers.iter().map(|timer| timer.due).min()?;
            let wait = next.saturating_duration_since(Instant::now());
            if !wait.is_zero() {
                std::thread::sleep(wait);
            }
            self.fire_due();
        }
    }

    fn said(&mut self, error: &JsValue) -> String {
        let message = reason(error, &mut self.context);
        if !message.is_empty() {
            return message;
        }
        error.as_object()
            .and_then(|object| object.get(js_string!("name"), &mut self.context).ok())
            .map(|name| name.to_string(&mut self.context).map(|text| text.to_std_string_lossy()).unwrap_or_default())
            .unwrap_or_default()
    }

    fn call(&mut self, object: &JsObject, name: &str, args: &[JsValue]) -> JsResult<JsValue> {
        let function = object.get(JsString::from(name), &mut self.context)?;
        let function = function.as_object().and_then(JsFunction::from_object)
            .ok_or_else(|| JsNativeError::typ().with_message(format!("the kit has no {name}")))?;
        function.call(&JsValue::undefined(), args, &mut self.context)
    }
}

fn promise_of(value: &JsValue) -> JsResult<JsPromise> {
    let object = value.as_object().ok_or_else(|| JsNativeError::typ().with_message("not a promise"))?;
    JsPromise::from_object(object)
}

fn engine_events() -> Value {
    let mut nouns: Vec<(String, Vec<Value>)> = Vec::new();
    for event in super::super::CALL_EVENTS.iter().chain(super::super::HOOK_EVENTS.iter()) {
        let Some((noun, method)) = event.split_once('.') else { continue };
        let entry = json!([method, matches!(*event, "process.spawn" | "turn.step")]);
        match nouns.iter_mut().find(|(name, _)| name == noun) {
            Some((_, methods)) => methods.push(entry),
            None => nouns.push((noun.to_string(), vec![entry])),
        }
    }
    let classic: Vec<Value> = crate::plugin_hooks::EVENTS.iter().map(|event| json!([event, false])).collect();
    let mut events: Vec<Value> = nouns.into_iter().map(|(noun, methods)| json!([noun, methods])).collect();
    events.push(json!(["classic", classic]));
    Value::Array(events)
}

fn failed_file(file: &str, error: String) -> Value {
    json!({ "file": file, "results": [], "error": error })
}

fn results_of(text: &str) -> Option<Vec<Value>> {
    let results: Vec<Value> = serde_json::from_str(text).ok()?;
    results
        .iter()
        .all(|result| {
            result.get("title").is_some_and(Value::is_string)
                && result.get("ms").is_some_and(Value::is_number)
                && result.get("failure").is_some_and(|failure| failure.is_null() || failure.is_string())
                && result.get("advice").and_then(Value::as_array).is_some_and(|advice| advice.iter().all(Value::is_string))
        })
        .then_some(results)
}

pub(crate) fn run_file(root: &Path, file: &Path, shown: &str) -> Option<Value> {
    let (root, file, shown) = (root.to_path_buf(), file.to_path_buf(), shown.to_string());
    std::thread::Builder::new()
        .name("plugin-test".into())
        .stack_size(64 * 1024 * 1024)
        .spawn(move || run_in_thread(&root, &file, &shown))
        .ok()?
        .join()
        .ok()?
}

fn run_in_thread(root: &Path, file: &Path, shown: &str) -> Option<Value> {
    let plugin = file.strip_prefix(root).map_or_else(|_| file.display().to_string(), |relative| relative.display().to_string());
    let queue = Rc::new(Queue::default());
    let loader = Rc::new(TestLoader { plugin, kit: kit_sources(), kit_modules: RefCell::default(), testing: RefCell::default(), files: RefCell::default(), seated: RefCell::default() });
    let mut context = match Context::builder().job_executor(queue.clone()).module_loader(loader.clone()).build() {
        Ok(context) => context,
        Err(error) => return Some(failed_file(shown, error.to_string())),
    };
    context.runtime_limits_mut().set_recursion_limit(512);
    let clock = Rc::new(RefCell::new(Clock { started: Instant::now(), next: 0, timers: Vec::new() }));
    context.insert_data(clock.clone());
    context.insert_data(loader.clone());
    for (name, arity, function) in [
        ("__now", 0, native_now as boa_engine::native_function::NativeFunctionPointer),
        ("__stderr", 1, native_stderr),
        ("__timerSet", 3, native_timer_set),
        ("__timerClear", 1, native_timer_clear),
        ("__engineOpen", 1, native_engine_open),
        ("__moduleOpen", 3, native_module_open),
        ("__pluginModule", 1, native_plugin_module),
    ] {
        if let Err(error) = context.register_global_builtin_callable(JsString::from(name), arity, NativeFunction::from_fn_ptr(function)) {
            return Some(failed_file(shown, error.to_string()));
        }
    }
    let globals = [
        ("__events", engine_events()),
        ("__calls", json!(super::super::CALL_EVENTS.to_vec())),
        ("__root", json!(root.to_string_lossy())),
        ("__tmp", json!(std::env::temp_dir().join("claude-plugin-test").to_string_lossy())),
    ];
    for (name, value) in globals {
        let made = JsValue::from_json(&value, &mut context).and_then(|value| context.register_global_property(JsString::from(name), value, Attribute::all()));
        if let Err(error) = made {
            return Some(failed_file(shown, error.to_string()));
        }
    }
    let mut run = Run { context, queue, clock };
    let made = run_kit(&mut run, &loader, file, shown);
    if let Ok(realm) = &made.1 {
        let _ = run.call(realm, "clearAll", &[]);
    }
    run.clock.borrow_mut().timers.clear();
    loader.seated.borrow_mut().clear();
    made.0
}

fn run_kit(run: &mut Run, loader: &Rc<TestLoader>, file: &Path, shown: &str) -> (Option<Value>, Result<JsObject, ()>) {
    let realm = match run.context.eval(Source::from_bytes(REALM)) {
        Ok(value) => value.as_object(),
        Err(error) => return (Some(failed_file(shown, error.to_string())), Err(())),
    };
    let Some(realm) = realm else { return (Some(failed_file(shown, "the test realm made no host".into())), Err(())) };
    let kit = match load_kit(run, loader) {
        Ok(kit) => kit,
        Err(error) => return (Some(failed_file(shown, error)), Ok(realm)),
    };
    let host = match realm.get(js_string!("host"), &mut run.context) {
        Ok(host) => host,
        Err(error) => return (Some(failed_file(shown, error.to_string())), Ok(realm)),
    };
    let events = JsString::from(engine_events().to_string());
    if let Err(error) = run.call(&kit, "install", &[host, events.into()]) {
        let error = error.into_opaque(&mut run.context).unwrap_or_else(|_| JsValue::undefined());
        let text = run.said(&error);
        return (Some(failed_file(shown, text)), Ok(realm));
    }
    let loaded = loader.file_module(file, &mut run.context).map(|module| module.load_link_evaluate(&mut run.context));
    let loaded = match loaded {
        Ok(promise) => run.settle(&promise),
        Err(error) => Some(Err(error.into_opaque(&mut run.context).unwrap_or_else(|_| JsValue::undefined()))),
    };
    match loaded {
        None => return (None, Ok(realm)),
        Some(Err(error)) => {
            let text = run.said(&error);
            return (Some(failed_file(shown, text)), Ok(realm));
        }
        Some(Ok(_)) => {}
    }
    let finished = |run: &mut Run, error: &JsValue| failed_file(shown, format!("its tests did not finish: {}", run.said(error)));
    let ran = run.call(&kit, "run", &[]).and_then(|made| promise_of(&made));
    let ran = match ran {
        Ok(promise) => run.settle(&promise),
        Err(error) => Some(Err(error.into_opaque(&mut run.context).unwrap_or_else(|_| JsValue::undefined()))),
    };
    let report = match ran {
        None => return (None, Ok(realm)),
        Some(Err(error)) => finished(run, &error),
        Some(Ok(value)) => {
            let text = value.to_string(&mut run.context).map(|text| text.to_std_string_lossy()).unwrap_or_default();
            match results_of(&text) {
                None => failed_file(shown, "its tests did not finish: the kit answered results of the wrong shape".into()),
                Some(results) if results.is_empty() => failed_file(shown, "it declares no test(): nothing ran".into()),
                Some(results) => json!({ "file": shown, "results": results }),
            }
        }
    };
    for _ in 0..SETTLE_TICKS {
        run.jobs();
        run.fire_due();
    }
    let thrown: Vec<String> = run.call(&realm, "thrown", &[]).ok()
        .and_then(|made| made.to_json(&mut run.context).ok().flatten())
        .and_then(|made| serde_json::from_value(made).ok())
        .unwrap_or_default();
    if thrown.is_empty() || report.get("error").is_some() {
        return (Some(report), Ok(realm));
    }
    let mut report = report;
    if let Some(results) = report.get_mut("results").and_then(Value::as_array_mut) {
        results.push(json!({ "title": "the file ran to its end", "ms": 0, "failure": format!("a timer callback threw: {}", thrown.join("\n")), "advice": [] }));
    }
    (Some(report), Ok(realm))
}

fn load_kit(run: &mut Run, loader: &Rc<TestLoader>) -> Result<JsObject, String> {
    let entry = loader.kit_module(KIT_ENTRY, &mut run.context).map_err(|error| error.to_string())?;
    let promise = entry.load_link_evaluate(&mut run.context);
    match run.settle(&promise) {
        Some(Ok(_)) => {}
        Some(Err(error)) => return Err(run.said(&error)),
        None => return Err("the kit did not finish loading".into()),
    }
    let namespace = entry.namespace(&mut run.context);
    let names: Vec<JsString> = TESTING_EXPORTS.iter().map(|name| JsString::from(*name)).collect();
    let testing = Module::synthetic(
        &names,
        SyntheticModuleInitializer::from_copy_closure_with_captures(
            |module, namespace: &JsObject, context| {
                for name in TESTING_EXPORTS {
                    let value = namespace.get(JsString::from(name), context)?;
                    module.set_export(&JsString::from(name), value)?;
                }
                Ok(())
            },
            namespace.clone(),
        ),
        Some(PathBuf::from(TESTING)),
        None,
        &mut run.context,
    );
    *loader.testing.borrow_mut() = Some(testing);
    Ok(namespace)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_kit_resolves_its_imports_as_the_reference_does() {
        let kit = kit_sources();
        let has = |path: &str| kit.contains_key(path);
        assert!(kit.contains_key(KIT_ENTRY) && kit.contains_key("open-seat/open-seat.js"));
        assert_eq!(kit_resolve(&format!("{KIT_ALIAS}/installed"), "run/run.js", has).unwrap(), "installed/index.js");
        assert_eq!(kit_resolve("./run-case", "run/run.js", has).unwrap(), "run/run-case/index.js");
        assert_eq!(kit_resolve(".", "install/index.js", has).unwrap(), "install/index.js");
        assert_eq!(kit_resolve(KIT_ALIAS, "x.js", has).unwrap(), "index.js");
        assert_eq!(kit_resolve("fs", "run/run.js", has).unwrap_err(), "the kit's run/run.js imports fs, which is outside the kit");
        assert_eq!(kit_resolve("./nowhere", "run/run.js", has).unwrap_err(), "the kit's run/run.js imports ./nowhere, which is no module of it");
    }

    #[test]
    fn a_plugin_test_file_runs_its_tests_and_reports_each_result() {
        let root = std::env::temp_dir().join(format!("claude-plugin-test-run-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(root.join("tests")).unwrap();
        std::fs::write(root.join("tests/double.ts"), "export const double = (n: number): number => n * 2\n").unwrap();
        let file = root.join("tests/math.test.ts");
        std::fs::write(
            &file,
            "import { describe, expect, test } from 'claude-code/testing'\n\
             import { double } from './double'\n\
             describe('math', () => {\n\
               test('doubles', () => { expect(double(2)).toBe(4) })\n\
               test('miscounts', () => { expect(double(2)).toBe(5) })\n\
             })\n\
             test('waits', async () => {\n\
               await new Promise<void>((resolve) => setTimeout(resolve, 5))\n\
               expect([1, { a: 2 }]).toEqual([1, { a: 2 }])\n\
             })\n",
        )
        .unwrap();
        let report = run_file(&root, &file, "tests/math.test.ts").expect("a report");
        assert_eq!(report["file"], "tests/math.test.ts");
        assert!(report.get("error").is_none(), "{report}");
        let results = report["results"].as_array().unwrap();
        let titles: Vec<&str> = results.iter().map(|result| result["title"].as_str().unwrap()).collect();
        assert_eq!(titles, ["math > doubles", "math > miscounts", "waits"]);
        assert_eq!(results[0]["failure"], Value::Null);
        assert_eq!(results[2]["failure"], Value::Null, "{report}");
        let failure = results[1]["failure"].as_str().unwrap();
        assert!(failure.starts_with("Error: expect(received).toBe()\n\nExpected: 5\nReceived: 4"), "{failure}");
        assert!(results.iter().all(|result| result["ms"].as_f64().is_some_and(|ms| ms >= 0.0) && result["advice"] == json!([])));

        let empty = root.join("tests/empty.test.ts");
        std::fs::write(&empty, "import { test } from 'claude-code/testing'\nexport {}\n").unwrap();
        assert_eq!(run_file(&root, &empty, "tests/empty.test.ts"), Some(json!({ "file": "tests/empty.test.ts", "results": [], "error": "it declares no test(): nothing ran" })));
        let broken = root.join("tests/broken.test.ts");
        std::fs::write(&broken, "import { nothing } from './missing'\nnothing()\n").unwrap();
        let report = run_file(&root, &broken, "tests/broken.test.ts").unwrap();
        assert_eq!(report["results"], json!([]));
        assert!(report["error"].as_str().unwrap().contains("./missing"), "{report}");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn a_test_loads_its_hooks_into_an_engine_with_the_plugin_under_test() {
        let root = std::env::temp_dir().join(format!("claude-plugin-test-seat-{}", uuid::Uuid::new_v4()));
        for folder in [".claude-plugin", "hooks", "tests"] {
            std::fs::create_dir_all(root.join(folder)).unwrap();
        }
        std::fs::write(root.join(".claude-plugin/plugin.json"), r#"{"name":"counter"}"#).unwrap();
        std::fs::write(root.join("hooks/hooks.json"), r#"{"modules":["./register.ts"]}"#).unwrap();
        std::fs::write(
            root.join("hooks/register.ts"),
            "export function register(on: any) {\n\
               on('env.get', async ($, e, next) => {\n\
                 if (e.name !== 'GREETING') return next(e)\n\
                 const count = (await $.store.get('count')) ?? 0\n\
                 await $.store.set('count', count + 1)\n\
                 return { value: `hello #${count + 1}` }\n\
               })\n\
             }\n",
        )
        .unwrap();
        let file = root.join("tests/counter.test.ts");
        std::fs::write(
            &file,
            "import { expect, mock, test } from 'claude-code/testing'\n\
             test('counts', async ($, on) => {\n\
               mock.store(on, { count: 41 })\n\
               expect(await $.env.get({ name: 'GREETING' })).toBe('hello #42')\n\
               expect(await $.store.get({ key: 'count' })).toBe(42)\n\
             })\n\
             test('helper', { plugins: [{ name: 'echo', register: (on) => { on('env.get', () => ({ value: 'from echo' })) } }] }, async ($) => {\n\
               expect(await $.env.get({ name: 'OTHER' })).toBe('from echo')\n\
             })\n\
             test('unanswered', async ($) => {\n\
               await $.env.get({ name: 'GREETING' })\n\
             })\n\
             test('hook expect', async ($, on) => {\n\
               on('env.get', ($, e) => { expect(e.name).toBe('ELSE'); return { value: 'x' } })\n\
               await $.env.get({ name: 'PLAIN' }).catch(() => undefined)\n\
             })\n\
             test('bad stub', async ($, on) => {\n\
               on('store.get', () => 42)\n\
               await $.store.get({ key: 'k' }).catch(() => undefined)\n\
             })\n",
        )
        .unwrap();
        let report = run_file(&root, &file, "tests/counter.test.ts").expect("a report");
        assert!(report.get("error").is_none(), "{report}");
        let results = report["results"].as_array().unwrap();
        let titles: Vec<&str> = results.iter().map(|result| result["title"].as_str().unwrap()).collect();
        assert_eq!(titles, ["counts", "helper", "unanswered", "hook expect", "bad stub"]);
        assert_eq!(results[0]["failure"], Value::Null, "{report}");
        assert_eq!(results[1]["failure"], Value::Null, "{report}");
        let unanswered = results[2]["failure"].as_str().unwrap();
        assert!(unanswered.starts_with("Error: no implementation for env.get"), "{unanswered}");
        assert!(unanswered.contains("nothing beneath the plugins answers env.get: a test answers it with on('env.get', ...)"), "{unanswered}");
        assert!(unanswered.contains("the engine reported:\n  ") && unanswered.contains("\n  counter's env.get hook was skipped: counter: no implementation for store.get"), "{unanswered}");
        let expected = results[3]["failure"].as_str().unwrap();
        assert!(expected.starts_with("Error: expect(received).toBe()"), "{expected}");
        assert!(expected.contains("in the test's env.get hook"), "{expected}");
        let stub = results[4]["failure"].as_str().unwrap();
        assert!(stub.starts_with("returned "), "{stub}");
        assert!(stub.contains("in the test's store.get hook\n\nthe engine reported:\n  ") && stub.contains("\n  test's store.get hook was skipped: test: returned "), "{stub}");
        let _ = std::fs::remove_dir_all(root);
    }
}
