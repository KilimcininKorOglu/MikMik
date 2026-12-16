use std::{path::Path, rc::Rc};
use boa_engine::{
    context::HostHooks, realm::Realm, Context, JsArgs, JsError, JsNativeError, JsResult,
    JsString, JsValue, NativeFunction, Source,
};

pub(super) trait Channel {
    fn send(&mut self, message: String);
    fn read(&mut self) -> Option<String>;
}

#[cfg(windows)]
pub(super) const TIMED_OUT_EXIT: i32 = 3;

#[cfg(any(test, not(target_os = "macos")))]
const CPU_SECONDS: u64 = 30;

const ENGINE_STACK: usize = 1024 * 1024 * 1024;

const RECURSION_LIMIT: usize = 20_000;

const NATIVE_JSON_DEPTH: usize = 512;

const ENGINE_SOURCE: &str = "workflow-engine.js";

struct Hooks;
impl HostHooks for Hooks {
    fn ensure_can_compile_strings(&self, _: Realm, _: &[JsString], _: &JsString, _: bool, _: &mut Context) -> JsResult<()> {
        Err(JsNativeError::eval().with_message("Code generation from strings disallowed for this context").into())
    }
    fn local_timezone_offset_seconds(&self, _: i64) -> i32 { 0 }
}

struct Io(std::cell::RefCell<Box<dyn Channel>>);

fn io(context: &Context) -> &Io { context.get_data::<Io>().expect("the workflow channel") }

fn native_send(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let message = args.get_or_undefined(0).to_string(context)?.to_std_string_lossy();
    io(context).0.borrow_mut().send(message);
    Ok(JsValue::undefined())
}

fn native_read(_: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let line = io(context).0.borrow_mut().read();
    Ok(line.map_or(JsValue::null(), |line| JsString::from(line.as_str()).into()))
}

fn native_define(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let source = args.get_or_undefined(0).to_string(context)?.to_std_string_lossy();
    match context.eval(Source::from_bytes(source.as_bytes()).with_path(Path::new("workflow.js"))) {
        Ok(_) => Ok(JsValue::undefined()),
        Err(error) => error.into_opaque(context),
    }
}

fn native_json_deep(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let text = args.get_or_undefined(0).to_string(context)?;
    let (mut depth, mut quoted, mut escaped) = (0usize, false, false);
    for unit in text.iter() {
        if quoted {
            if escaped { escaped = false } else if unit == u16::from(b'\\') { escaped = true } else if unit == u16::from(b'"') { quoted = false }
        } else if unit == u16::from(b'"') {
            quoted = true;
        } else if unit == u16::from(b'[') || unit == u16::from(b'{') {
            depth += 1;
            if depth > NATIVE_JSON_DEPTH { return Ok(true.into()); }
        } else if unit == u16::from(b']') || unit == u16::from(b'}') {
            depth = depth.saturating_sub(1);
        }
    }
    Ok(false.into())
}

enum Stop {
    Thrown(String),
    Limit,
}

fn stop(error: JsError, context: &mut Context) -> Stop {
    match error.into_opaque(context) {
        Ok(value) => Stop::Thrown(value.to_string(context).map(|text| text.to_std_string_lossy()).unwrap_or_else(|_| "JavaScript exception".to_owned())),
        Err(_) => Stop::Limit,
    }
}

fn step(context: &mut Context, code: &str) -> Result<JsValue, Stop> {
    let value = context.eval(Source::from_bytes(code.as_bytes()).with_path(Path::new(ENGINE_SOURCE))).map_err(|error| stop(error, context))?;
    context.run_jobs().map_err(|error| stop(error, context))?;
    Ok(value)
}

pub(super) fn run(channel: Box<dyn Channel>, confine: impl FnOnce() -> bool) -> i32 {
    let Ok(mut context) = Context::builder().host_hooks(Rc::new(Hooks)).build() else { return 2 };
    context.runtime_limits_mut().set_recursion_limit(RECURSION_LIMIT);
    context.runtime_limits_mut().set_stack_size_limit(RECURSION_LIMIT * 256);
    if !confine() { return 2; }
    context.insert_data(Io(std::cell::RefCell::new(channel)));
    for (name, arity, function) in [
        ("__workflowSend", 1, native_send as boa_engine::native_function::NativeFunctionPointer),
        ("__workflowRead", 0, native_read),
        ("__workflowDefine", 1, native_define),
        ("__workflowJsonDeep", 1, native_json_deep),
    ] {
        if context.register_global_builtin_callable(JsString::from(name), arity, NativeFunction::from_fn_ptr(function)).is_err() { return 2; }
    }
    let report = |context: &mut Context, error: String| io(context).0.borrow_mut().send(serde_json::json!({"type": "error", "error": error}).to_string());
    // The bootstrap starts the script in the jobs its own evaluation queues.
    let steps = [include_str!("../workflow_js_boa.js"), include_str!("../workflow_js_bootstrap.js")].into_iter().map(Some).chain(std::iter::repeat(None));
    for code in steps {
        match step(&mut context, code.unwrap_or("__workflowPump()")) {
            Ok(done) if code.is_none() && done.to_boolean() => return 0,
            Ok(_) => {}
            Err(Stop::Thrown(error)) => { report(&mut context, error); return 2; }
            // JavaScriptCore's stack overflow is a `RangeError` the bootstrap
            // reports; Boa's ends the script where it stands.
            Err(Stop::Limit) => { report(&mut context, "RangeError: Maximum call stack size exceeded.".to_owned()); return 0; }
        }
    }
    unreachable!("the steps never run out")
}

#[cfg(not(target_os = "macos"))]
struct Stdio;
#[cfg(not(target_os = "macos"))]
impl Channel for Stdio {
    fn send(&mut self, message: String) {
        if message.len() >= super::MAX_MESSAGE || message.contains('\n') { std::process::exit(2); }
        use std::io::Write;
        let mut output = std::io::stdout().lock();
        if writeln!(output, "{message}").and_then(|_| output.flush()).is_err() { std::process::exit(2); }
    }
    fn read(&mut self) -> Option<String> {
        use std::io::{BufRead, Read};
        let mut line = Vec::new();
        let result = std::io::stdin().lock().take((super::MAX_MESSAGE + 1) as u64).read_until(b'\n', &mut line);
        if !matches!(result, Ok(n) if n > 0) { return None; }
        if line.len() > super::MAX_MESSAGE || line.last() != Some(&b'\n') { std::process::exit(2); }
        line.pop();
        let Ok(line) = String::from_utf8(line) else { std::process::exit(2) };
        Some(line)
    }
}

#[cfg(not(target_os = "macos"))]
pub(super) fn helper() -> i32 {
    #[cfg(unix)]
    {
        if crate::code_mode::realm_child::restrict_process().is_err() { return 2; }
        // Linux sends `SIGKILL` rather than `SIGXCPU` when the soft limit
        // equals the hard one.
        let limit = libc::rlimit { rlim_cur: CPU_SECONDS as libc::rlim_t, rlim_max: CPU_SECONDS as libc::rlim_t + 1 };
        // SAFETY: setrlimit with a valid limit for this process.
        if unsafe { libc::setrlimit(libc::RLIMIT_CPU, &limit) } != 0 { return 2; }
    }
    #[cfg(windows)]
    if !watch_cpu() { return 2; }
    let engine = std::thread::Builder::new().name("workflow-js".to_owned()).stack_size(ENGINE_STACK)
        .spawn(|| run(Box::new(Stdio), crate::code_mode::realm_child::enter_sandbox));
    match engine.map(|engine| engine.join()) {
        Ok(Ok(status)) => status,
        _ => 2,
    }
}

#[cfg(any(windows, test))]
fn cpu_limit_reached(kernel: u64, user: u64) -> bool {
    kernel.saturating_add(user) >= CPU_SECONDS * 10_000_000
}

#[test]
fn windows_workflow_counts_only_process_time_against_the_budget() {
    assert!(!cpu_limit_reached(10_000_000, 289_999_999));
    assert!(cpu_limit_reached(10_000_000, 290_000_000));
}

#[cfg(windows)]
fn watch_cpu() -> bool {
    use windows_sys::Win32::{Foundation::FILETIME, System::Threading::{GetCurrentProcess, GetProcessTimes}};
    fn expired() -> Option<bool> {
        let zero = FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 };
        let (mut created, mut exited, mut kernel, mut user) = (zero, zero, zero, zero);
        // SAFETY: the process's own pseudo-handle and four valid out-pointers.
        if unsafe { GetProcessTimes(GetCurrentProcess(), &mut created, &mut exited, &mut kernel, &mut user) } == 0 { return None; }
        let ticks = |time: FILETIME| (u64::from(time.dwHighDateTime) << 32) | u64::from(time.dwLowDateTime);
        Some(cpu_limit_reached(ticks(kernel), ticks(user)))
    }
    if expired().is_none() { return false; }
    std::thread::Builder::new().name("workflow-js-cpu".to_owned()).spawn(|| loop {
        std::thread::sleep(std::time::Duration::from_millis(100));
        if expired().unwrap_or(true) { std::process::exit(TIMED_OUT_EXIT); }
    }).is_ok()
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    pub(in crate::workflow_js) struct Scripted { pub setup: Option<String>, pub sent: Arc<Mutex<Vec<String>>> }
    impl Channel for Scripted {
        fn send(&mut self, message: String) { self.sent.lock().unwrap().push(message); }
        fn read(&mut self) -> Option<String> {
            if let Some(setup) = self.setup.take() { return Some(setup); }
            let last = self.sent.lock().unwrap().last().cloned()?;
            let id = serde_json::from_str::<serde_json::Value>(&last).ok()?.get("id")?.as_u64()?;
            Some(serde_json::json!({"id": id, "ok": true, "value": null}).to_string())
        }
    }

    pub(in crate::workflow_js) fn sent_for_setup(setup: String) -> (Vec<String>, i32) {
        let sent = Arc::new(Mutex::new(Vec::new()));
        let channel = Scripted { setup: Some(setup), sent: sent.clone() };
        let status = std::thread::Builder::new().stack_size(ENGINE_STACK)
            .spawn(move || run(Box::new(channel), || true)).expect("an engine thread").join().expect("the engine ran");
        let sent = sent.lock().unwrap().clone();
        (sent, status)
    }

    fn sent(body: &str) -> Vec<String> {
        let script = crate::workflow_parse::instrument(body).expect("a body the launch step reads").script;
        let setup = serde_json::json!({"source": script.body, "functions": script.functions, "lowered": script.lowered, "tails": script.tails, "hasArgs": false, "args": null, "budgetTotal": null, "check": false});
        sent_for_setup(setup.to_string()).0
    }

    fn result(body: &str) -> serde_json::Value {
        let sent = sent(body);
        serde_json::from_str(sent.last().expect("a last message")).expect("a JSON message")
    }

    #[test]
    fn a_script_recursing_past_the_frame_limit_ends_with_javascriptcores_range_error() {
        let value = result("const deeper = n => 1 + deeper(n + 1)\ndeeper(0)");
        assert_eq!(value, serde_json::json!({"type": "error", "error": "RangeError: Maximum call stack size exceeded."}));
        let value = result("const down = n => n === 0 ? 0 : 1 + [n - 1].map(down)[0]\nreturn down(5000)");
        assert_eq!(value["value"], 5000);
    }
}
