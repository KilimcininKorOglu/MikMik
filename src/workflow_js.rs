use anyhow::{anyhow, bail, Context, Result};
use serde::Deserialize;
use serde_json::{json, Value};
use std::future::Future;
use std::pin::Pin;
use std::sync::{atomic::{AtomicBool, Ordering}, Arc};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::task::JoinSet;

use crate::workflow_parse::Instrumented;

pub trait WorkflowJsHost: Send + Sync + 'static {
    fn call(&self, operation: &str, args: Vec<Value>, cancelled: Arc<AtomicBool>) -> Pin<Box<dyn Future<Output = std::result::Result<Value, String>> + Send + '_>>;
}

const MAX_MESSAGE: usize = 4 * 1024 * 1024;

const MAX_MESSAGE_DEPTH: usize = 100_002;

pub(crate) const RUN_STACK: usize = 512 * 1024 * 1024;

pub(crate) fn read_deep(bytes: &[u8]) -> Result<Value> {
    let (mut depth, mut quoted, mut escaped) = (0usize, false, false);
    for &byte in bytes {
        if quoted {
            if escaped { escaped = false } else if byte == b'\\' { escaped = true } else if byte == b'"' { quoted = false }
            continue;
        }
        match byte {
            b'"' => quoted = true,
            b'[' | b'{' => {
                depth += 1;
                if depth > MAX_MESSAGE_DEPTH { bail!("workflow value nests deeper than {MAX_MESSAGE_DEPTH} levels"); }
            }
            b']' | b'}' => depth = depth.saturating_sub(1),
            _ => {}
        }
    }
    let mut reader = serde_json::Deserializer::from_slice(bytes);
    reader.disable_recursion_limit();
    let value = Value::deserialize(&mut reader)?;
    reader.end()?;
    Ok(value)
}

#[cfg(target_os = "macos")]
pub(crate) fn enter_code_mode_sandbox() -> bool {
    unsafe { native::enter_deny_all_or_inherit() }
}

#[cfg(any(test, not(target_os = "macos")))]
mod boa;

async fn send_message(stdin: &mut tokio::process::ChildStdin, message: &[u8], cancelled: &AtomicBool) -> Result<()> {
    let write = stdin.write_all(message);
    tokio::pin!(write);
    let mut interval = tokio::time::interval(Duration::from_millis(50));
    loop {
        tokio::select! {
            result = &mut write => return result.context("sending workflow helper message"),
            _ = interval.tick() => if cancelled.load(Ordering::SeqCst) { bail!("workflow cancelled"); },
        }
    }
}

struct NoHost;
impl WorkflowJsHost for NoHost {
    fn call(&self, _: &str, _: Vec<Value>, _: Arc<AtomicBool>) -> Pin<Box<dyn Future<Output = std::result::Result<Value, String>> + Send + '_>> {
        Box::pin(async { Err("workflow is not running".to_owned()) })
    }
}

pub async fn compile(source: &str, cancelled: Arc<AtomicBool>) -> Result<std::result::Result<Instrumented, String>> {
    let body = crate::workflow_parse::script_body(source).ok_or_else(|| anyhow!("workflow script does not parse"))?;
    let syntax_error = |error: anyhow::Error| match error.downcast::<SyntaxFailure>() {
        Ok(SyntaxFailure(message)) => Ok(format!("SyntaxError: {message}")),
        Err(error) => Err(error),
    };
    let launch = match crate::workflow_parse::instrument(&body) {
        Ok(launch) => launch,
        // The engine's check comes before the transform's parse.
        Err(message) => return Ok(Err(match run(&body, &[], &[], &[], None, None, Arc::new(NoHost), cancelled, true).await {
            Ok(_) => format!("SyntaxError: {message}"),
            Err(error) => syntax_error(error)?,
        })),
    };
    if let Some(error) = launch.compile_error {
        return Ok(Err(format!("SyntaxError: {error}")));
    }
    if let Err(error) = run(&launch.script.body, &[], &[], &[], None, None, Arc::new(NoHost), cancelled, true).await {
        return Ok(Err(syntax_error(error)?));
    }
    if let Some(refusal) = launch.refusal {
        return Ok(Err(format!("SyntaxError: {refusal}")));
    }
    Ok(Ok(launch.script))
}

#[derive(Debug)]
struct SyntaxFailure(String);
impl std::fmt::Display for SyntaxFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { f.write_str(&self.0) }
}
impl std::error::Error for SyntaxFailure {}

pub async fn execute(script: &Instrumented, args: Option<Value>, budget_total: Option<u64>, host: Arc<dyn WorkflowJsHost>, cancelled: Arc<AtomicBool>) -> Result<Option<Value>> {
    run(&script.body, &script.functions, &script.lowered, &script.tails, args, budget_total, host, cancelled, false).await
}

fn timed_out(status: std::process::ExitStatus) -> bool {
    #[cfg(unix)]
    { use std::os::unix::process::ExitStatusExt; status.signal() == Some(libc::SIGXCPU) }
    #[cfg(windows)]
    { status.code() == Some(boa::TIMED_OUT_EXIT) }
}

fn helper_environment() -> impl Iterator<Item = (&'static str, &'static str)> {
    let engine: &'static [(&'static str, &'static str)] = if cfg!(target_os = "macos") { &[("JSC_useJIT", "false"), ("GIGACAGE_ENABLED", "0")] } else { &[] };
    std::iter::once(("TZ", "UTC")).chain(engine.iter().copied())
}

#[allow(clippy::too_many_arguments)]
async fn run(source: &str, functions: &[([usize; 4], Option<String>)], lowered: &[[usize; 5]], tails: &[[usize; 2]], args: Option<Value>, budget_total: Option<u64>, host: Arc<dyn WorkflowJsHost>, cancelled: Arc<AtomicBool>, check: bool) -> Result<Option<Value>> {
    {
        if source.len() > 524_288 { bail!("workflow script exceeds the size limit"); }
        if cancelled.load(Ordering::SeqCst) { bail!("workflow cancelled"); }
        let mut command = crate::platform::command_async(std::env::current_exe().context("locating workflow sandbox helper")?);
        #[cfg(not(test))]
        command.arg("--workflow-js-sandbox-helper");
        // Under test the helper is this test binary's `helper_entry`.
        #[cfg(test)]
        command.args(["--exact", "workflow_js::tests::helper_entry", "--ignored", "--nocapture", "--quiet"]);
        command.env_clear().envs(helper_environment());
        #[cfg(test)]
        command.env("__WORKFLOW_HELPER_TEST", "1");
        let mut child = command
            .stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::null())
            .kill_on_drop(true).spawn().context("starting workflow sandbox helper")?;
        let mut stdin = child.stdin.take().ok_or_else(|| anyhow!("workflow helper stdin unavailable"))?;
        let mut stdout = BufReader::new(child.stdout.take().ok_or_else(|| anyhow!("workflow helper stdout unavailable"))?);
        let setup = json!({"source": source, "functions": functions, "lowered": lowered, "tails": tails, "hasArgs": args.is_some(), "args": args, "budgetTotal": budget_total, "check": check});
        let mut initial = serde_json::to_vec(&setup)?;
        if initial.len() >= MAX_MESSAGE { bail!("workflow input exceeds the size limit"); }
        initial.push(b'\n');
        send_message(&mut stdin, &initial, &cancelled).await?;
        let mut calls = JoinSet::new();
        let invocation_cancel = Arc::new(AtomicBool::new(false));
        let mut interval = tokio::time::interval(Duration::from_millis(50));
        let mut line = Vec::new();
        let mut outgoing = std::collections::VecDeque::<Vec<u8>>::new();
        let mut outgoing_bytes = 0usize;
        let mut outgoing_offset = 0usize;
        let mut result: Result<Option<Value>> = async { loop {
            tokio::select! {
                _ = interval.tick() => if cancelled.load(Ordering::SeqCst) { bail!("workflow cancelled"); },
                written = stdin.write(outgoing.front().map(|message| &message[outgoing_offset..]).unwrap_or(&[])), if !outgoing.is_empty() => {
                    let written = written.context("sending workflow callback result")?;
                    if written == 0 { bail!("workflow helper closed its input"); }
                    outgoing_offset += written;
                    outgoing_bytes -= written;
                    if outgoing_offset == outgoing.front().unwrap().len() {
                        outgoing.pop_front();
                        outgoing_offset = 0;
                    }
                }
                joined = calls.join_next(), if !calls.is_empty() => {
                    let (id, response) = joined.ok_or_else(|| anyhow!("workflow callback ended unexpectedly"))?.context("workflow callback failed")?;
                    if cancelled.load(Ordering::SeqCst) { bail!("workflow cancelled"); }
                    let message = match response {
                        Ok(value) => json!({"id": id, "ok": true, "value": value}),
                        Err(error) => json!({"id": id, "ok": false, "error": error}),
                    };
                    let mut encoded = serde_json::to_vec(&message)?;
                    if encoded.len() >= MAX_MESSAGE { bail!("workflow callback response exceeds the size limit"); }
                    encoded.push(b'\n');
                    outgoing_bytes += encoded.len();
                    if outgoing_bytes > 16 * 1024 * 1024 { bail!("workflow callback queue exceeds the size limit"); }
                    outgoing.push_back(encoded);
                }
                result = async { (&mut stdout).take((MAX_MESSAGE + 1) as u64).read_until(b'\n', &mut line).await } => {
                    let size = result.context("reading workflow helper")?;
                    if size == 0 { return Err(anyhow!(HelperExited)); }
                    if line.len() > MAX_MESSAGE || line.last() != Some(&b'\n') { bail!("workflow helper message exceeds the size limit"); }
                    // The test harness's own lines come before the helper's.
                    #[cfg(test)]
                    if line.first() != Some(&b'{') { line.clear(); continue; }
                    let message: Value = if check { serde_json::from_slice(&line).map_err(anyhow::Error::from) } else { read_deep(&line) }.context("invalid workflow helper message")?;
                    line.clear();
                    match message.get("type").and_then(Value::as_str) {
                        Some("result") => {
                            if cancelled.load(Ordering::SeqCst) { bail!("workflow cancelled"); }
                            return Ok(message.get("value").cloned());
                        }
                        Some("error") => bail!("{}", message.get("error").and_then(Value::as_str).unwrap_or("workflow JavaScript error")),
                        Some("checked") if check => return Ok(None),
                        Some("syntax") => {
                            let text = message.get("message").and_then(Value::as_str).unwrap_or("Syntax error");
                            return Err(SyntaxFailure(text.to_owned()).into());
                        }
                        Some("call") => {
                            if cancelled.load(Ordering::SeqCst) { bail!("workflow cancelled"); }
                            if calls.len() >= 4096 { bail!("too many pending workflow callbacks"); }
                            let id = message.get("id").and_then(Value::as_u64).ok_or_else(|| anyhow!("invalid workflow callback id"))?;
                            let operation = message.get("operation").and_then(Value::as_str).ok_or_else(|| anyhow!("invalid workflow callback operation"))?.to_owned();
                            if !matches!(operation.as_str(), "agent" | "workflow" | "phase" | "log" | "spent" | "sleep" | "failure") { bail!("unknown workflow callback"); }
                            let args = message.get("args").and_then(Value::as_array).ok_or_else(|| anyhow!("invalid workflow callback arguments"))?.clone();
                            let host = host.clone();
                            let cancelled = invocation_cancel.clone();
                            calls.spawn(async move {
                                let response = if cancelled.load(Ordering::SeqCst) { Err("workflow cancelled".to_owned()) } else { host.call(&operation, args, cancelled).await };
                                (id, response)
                            });
                        }
                        _ => bail!("invalid workflow helper message type"),
                    }
                }
            }
        }}.await;
        invocation_cancel.store(true, Ordering::SeqCst);
        drop(stdin);
        drop(stdout);
        if result.as_ref().is_err_and(|error| error.is::<HelperExited>()) {
            if let Ok(Ok(status)) = tokio::time::timeout(Duration::from_secs(2), child.wait()).await {
                result = Err(if timed_out(status) {
                    anyhow!("Error: Script execution timed out after 30000ms")
                } else {
                    anyhow!("workflow sandbox helper exited unexpectedly")
                });
            }
        }
        drop(child);
        while let Some(joined) = calls.join_next().await {
            if let Err(error) = joined {
                if result.is_ok() { result = Err(anyhow!(error).context("workflow callback failed")); }
            }
        }
        if result.is_ok() && cancelled.load(Ordering::SeqCst) { bail!("workflow cancelled"); }
        result
    }
}

#[derive(Debug)]
struct HelperExited;
impl std::fmt::Display for HelperExited {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { f.write_str("workflow sandbox helper exited unexpectedly") }
}
impl std::error::Error for HelperExited {}

#[cfg(target_os = "macos")]
mod native {
    use std::ffi::{c_char, c_int, c_uint, c_void, CStr, CString};
    use std::io::{self, BufRead, Read, Write};
    use std::ptr;

    type Context = *const c_void;
    type Object = *mut c_void;
    type Value = *const c_void;
    type StringRef = *mut c_void;
    type Callback = unsafe extern "C" fn(Context, Object, Object, usize, *const Value, *mut Value) -> Value;

    #[link(name = "JavaScriptCore", kind = "framework")]
    extern "C" {
        fn JSGlobalContextCreate(class: *const c_void) -> Context;
        fn JSGlobalContextRelease(ctx: Context);
        fn JSContextGetGlobalObject(ctx: Context) -> Object;
        fn JSStringCreateWithUTF8CString(s: *const c_char) -> StringRef;
        fn JSStringRelease(s: StringRef);
        fn JSStringGetMaximumUTF8CStringSize(s: StringRef) -> usize;
        fn JSStringGetUTF8CString(s: StringRef, buffer: *mut c_char, size: usize) -> usize;
        fn JSObjectMakeFunctionWithCallback(ctx: Context, name: StringRef, callback: Callback) -> Object;
        fn JSObjectSetProperty(ctx: Context, object: Object, name: StringRef, value: Value, attributes: c_uint, exception: *mut Value);
        fn JSEvaluateScript(ctx: Context, script: StringRef, this: Object, source: StringRef, line: c_int, exception: *mut Value) -> Value;
        fn JSValueToStringCopy(ctx: Context, value: Value, exception: *mut Value) -> StringRef;
        fn JSValueMakeString(ctx: Context, value: StringRef) -> Value;
        fn JSValueMakeNull(ctx: Context) -> Value;
        fn JSValueMakeUndefined(ctx: Context) -> Value;
        fn JSValueToBoolean(ctx: Context, value: Value) -> bool;
    }
    #[link(name = "sandbox")]
    extern "C" {
        fn sandbox_init(profile: *const c_char, flags: u64, error: *mut *mut c_char) -> c_int;
        fn sandbox_free_error(error: *mut c_char);
        fn sandbox_check(pid: c_int, operation: *const c_char, kind: c_int) -> c_int;
    }

    unsafe fn js_string(text: &str) -> StringRef {
        match CString::new(text) { Ok(s) => JSStringCreateWithUTF8CString(s.as_ptr()), Err(_) => ptr::null_mut() }
    }
    unsafe fn text(ctx: Context, value: Value) -> Option<String> {
        let string = JSValueToStringCopy(ctx, value, ptr::null_mut());
        if string.is_null() { return None; }
        let mut buffer = vec![0u8; JSStringGetMaximumUTF8CStringSize(string)];
        let len = JSStringGetUTF8CString(string, buffer.as_mut_ptr().cast(), buffer.len());
        JSStringRelease(string);
        if len == 0 { return None; }
        String::from_utf8(buffer[..len - 1].to_vec()).ok()
    }
    unsafe extern "C" fn send(ctx: Context, _: Object, _: Object, count: usize, values: *const Value, _: *mut Value) -> Value {
        if count != 1 { std::process::exit(2); }
        let Some(message) = text(ctx, *values) else { std::process::exit(2); };
        if message.len() >= super::MAX_MESSAGE || message.contains('\n') { std::process::exit(2); }
        let mut output = io::stdout().lock();
        if writeln!(output, "{message}").and_then(|_| output.flush()).is_err() { std::process::exit(2); }
        JSValueMakeUndefined(ctx)
    }
    unsafe extern "C" fn read(ctx: Context, _: Object, _: Object, _: usize, _: *const Value, _: *mut Value) -> Value {
        let mut line = Vec::new();
        let result = io::stdin().lock().take((super::MAX_MESSAGE + 1) as u64).read_until(b'\n', &mut line);
        if !matches!(result, Ok(n) if n > 0) { return JSValueMakeNull(ctx); }
        if line.len() > super::MAX_MESSAGE || line.last() != Some(&b'\n') { std::process::exit(2); }
        line.pop();
        let Ok(line) = String::from_utf8(line) else { std::process::exit(2); };
        let string = js_string(&line);
        if string.is_null() { std::process::exit(2); }
        let result = JSValueMakeString(ctx, string);
        JSStringRelease(string);
        result
    }
    unsafe extern "C" fn define(ctx: Context, _: Object, _: Object, count: usize, values: *const Value, _: *mut Value) -> Value {
        if count != 1 { std::process::exit(2); }
        let Some(source) = text(ctx, *values) else { std::process::exit(2); };
        let script = js_string(&source);
        if script.is_null() { std::process::exit(2); }
        let url = js_string("workflow.js");
        let mut exception = ptr::null();
        JSEvaluateScript(ctx, script, ptr::null_mut(), url, 1, &mut exception);
        JSStringRelease(script);
        JSStringRelease(url);
        if exception.is_null() { JSValueMakeUndefined(ctx) } else { exception }
    }
    unsafe fn evaluate(ctx: Context, script: &str) -> std::result::Result<Value, String> {
        let source = js_string(script);
        if source.is_null() { return Err("invalid JavaScript source".to_owned()); }
        let mut exception = ptr::null();
        let result = JSEvaluateScript(ctx, source, ptr::null_mut(), ptr::null_mut(), 1, &mut exception);
        JSStringRelease(source);
        if !exception.is_null() { return Err(text(ctx, exception).unwrap_or_else(|| "JavaScript exception".to_owned())); }
        if result.is_null() { return Err("JavaScript evaluation failed".to_owned()); }
        Ok(result)
    }
    unsafe fn install(ctx: Context, name: &str, callback: Callback) {
        let name = js_string(name);
        let function = JSObjectMakeFunctionWithCallback(ctx, name, callback);
        let mut exception = ptr::null();
        JSObjectSetProperty(ctx, JSContextGetGlobalObject(ctx), name, function.cast_const(), 0, &mut exception);
        JSStringRelease(name);
        if !exception.is_null() { std::process::exit(2); }
    }
    unsafe fn limit(resource: c_int, value: libc::rlim_t) -> bool {
        libc::setrlimit(resource, &libc::rlimit { rlim_cur: value, rlim_max: value }) == 0
    }

    unsafe fn limit_memory_growth() -> bool {
        let mut inherited: libc::rlimit = std::mem::zeroed();
        if libc::getrlimit(libc::RLIMIT_DATA, &mut inherited) != 0 { return false; }
        let mut low = 0;
        let mut high = inherited.rlim_cur;
        // Darwin accounts existing virtual mappings against RLIMIT_DATA.
        while low < high {
            let mid = low + (high - low) / 2;
            let probe = libc::rlimit { rlim_cur: mid, rlim_max: inherited.rlim_max };
            if libc::setrlimit(libc::RLIMIT_DATA, &probe) == 0 {
                high = mid;
            } else if *libc::__error() == libc::EINVAL {
                low = mid + 1;
            } else {
                return false;
            }
        }
        let Some(cap) = high.checked_add(1024 * 1024 * 1024) else { return false; };
        let cap = cap.min(inherited.rlim_cur).min(inherited.rlim_max);
        limit(libc::RLIMIT_DATA, cap)
    }
    unsafe fn isolation_verified() -> bool {
        let fd = libc::open(b"/dev/null\0".as_ptr().cast(), libc::O_RDONLY);
        if fd >= 0 {
            libc::close(fd);
            return false;
        }
        if !matches!(*libc::__error(), libc::EACCES | libc::EPERM) { return false; }

        let socket = libc::socket(libc::AF_INET, libc::SOCK_STREAM, 0);
        if socket >= 0 {
            let mut address: libc::sockaddr_in = std::mem::zeroed();
            address.sin_len = std::mem::size_of::<libc::sockaddr_in>() as u8;
            address.sin_family = libc::AF_INET as u8;
            address.sin_port = 9u16.to_be();
            address.sin_addr.s_addr = u32::from_ne_bytes([127, 0, 0, 1]);
            let connected = libc::connect(socket, (&address as *const libc::sockaddr_in).cast(), std::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t);
            let error = *libc::__error();
            libc::close(socket);
            if connected == 0 || !matches!(error, libc::EACCES | libc::EPERM) { return false; }
        } else if !matches!(*libc::__error(), libc::EACCES | libc::EPERM) {
            return false;
        }

        let path = b"/usr/bin/true\0";
        let mut pid = 0;
        let argv = [path.as_ptr().cast::<c_char>() as *mut c_char, ptr::null_mut()];
        let env = [ptr::null_mut()];
        let status = libc::posix_spawn(&mut pid, path.as_ptr().cast(), ptr::null(), ptr::null(), argv.as_ptr(), env.as_ptr());
        if status == 0 {
            libc::kill(pid, libc::SIGKILL);
            libc::waitpid(pid, ptr::null_mut(), 0);
            return false;
        }
        matches!(status, libc::EACCES | libc::EPERM)
    }
    pub(super) unsafe fn enter_deny_all() -> bool {
        let profile = CStr::from_bytes_with_nul_unchecked(b"(version 1)(deny default)\0");
        let mut error = ptr::null_mut();
        if sandbox_init(profile.as_ptr(), 0, &mut error) != 0 {
            if !error.is_null() { sandbox_free_error(error); }
            return false;
        }
        isolation_verified()
    }
    pub(super) unsafe fn enter_deny_all_or_inherit() -> bool {
        if sandbox_check(std::process::id() as c_int, ptr::null(), 0) != 0 { return true; }
        enter_deny_all()
    }

    pub fn run() -> i32 {
        unsafe {
            if !matches!(crate::platform::close_inherited_descriptors(), Ok(true)) { return 2; }
            if !limit(libc::RLIMIT_CPU, 30) || !limit(libc::RLIMIT_CORE, 0) { return 2; }
            let ctx = JSGlobalContextCreate(ptr::null());
            if ctx.is_null() { return 2; }
            // ICU maps its data file on first use, which the sandbox below
            // refuses: a number formatted now maps it for every later
            // formatter, collator and zone (`toLocaleString` would fail
            // with `Failed to format a number.`).
            let _ = evaluate(ctx, "(0).toLocaleString()");
            if !limit_memory_growth() {
                JSGlobalContextRelease(ctx);
                return 2;
            }
            if !enter_deny_all() {
                JSGlobalContextRelease(ctx);
                return 2;
            }
            install(ctx, "__workflowSend", send);
            install(ctx, "__workflowRead", read);
            install(ctx, "__workflowDefine", define);
            let status = match evaluate(ctx, include_str!("workflow_js_jsc.js")).and_then(|_| evaluate(ctx, include_str!("workflow_js_bootstrap.js"))) {
                Ok(_) => loop {
                    match evaluate(ctx, "__workflowPump()") {
                        Ok(value) if JSValueToBoolean(ctx, value) => break 0,
                        Ok(_) => {},
                        Err(error) => {
                            let _ = writeln!(io::stdout(), "{}", serde_json::json!({"type":"error", "error":error}));
                            break 2;
                        }
                    }
                },
                Err(error) => {
                    let _ = writeln!(io::stdout(), "{}", serde_json::json!({"type":"error", "error":error}));
                    2
                }
            };
            JSGlobalContextRelease(ctx);
            status
        }
    }

    #[cfg(test)]
    pub(super) mod tests {
        use super::*;
        use std::cell::RefCell;

        thread_local! {
            static SETUP: RefCell<Option<String>> = const { RefCell::new(None) };
            static SENT: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
        }

        unsafe extern "C" fn test_send(ctx: Context, _: Object, _: Object, _: usize, values: *const Value, _: *mut Value) -> Value {
            let message = text(ctx, *values).expect("a message");
            SENT.with(|sent| sent.borrow_mut().push(message));
            JSValueMakeUndefined(ctx)
        }

        unsafe extern "C" fn test_read(ctx: Context, _: Object, _: Object, _: usize, _: *const Value, _: *mut Value) -> Value {
            let line = SETUP.with(|setup| setup.borrow_mut().take()).unwrap_or_else(|| {
                let last = SENT.with(|sent| sent.borrow().last().cloned()).expect("a call to answer");
                let id = serde_json::from_str::<serde_json::Value>(&last).ok().and_then(|call| call["id"].as_u64()).expect("a call id");
                serde_json::json!({"id": id, "ok": true, "value": null}).to_string()
            });
            let string = js_string(&line);
            let value = JSValueMakeString(ctx, string);
            JSStringRelease(string);
            value
        }

        pub(in crate::workflow_js) fn sent_for_setup(setup: String) -> Vec<String> {
            SETUP.with(|slot| *slot.borrow_mut() = Some(setup));
            SENT.with(|sent| sent.borrow_mut().clear());
            unsafe {
                let ctx = JSGlobalContextCreate(ptr::null());
                install(ctx, "__workflowSend", test_send);
                install(ctx, "__workflowRead", test_read);
                install(ctx, "__workflowDefine", define);
                evaluate(ctx, include_str!("workflow_js_jsc.js")).expect("the prelude runs");
                evaluate(ctx, include_str!("workflow_js_bootstrap.js")).expect("the bootstrap runs");
                while !JSValueToBoolean(ctx, evaluate(ctx, "__workflowPump()").expect("a pump")) {}
                JSGlobalContextRelease(ctx);
            }
            SENT.with(|sent| sent.borrow().clone())
        }
    }
}

pub fn helper_main() -> i32 {
    #[cfg(target_os = "macos")]
    { native::run() }
    #[cfg(not(target_os = "macos"))]
    { boa::helper() }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn on_run_stack<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> T {
        std::thread::Builder::new().stack_size(RUN_STACK).spawn(work).expect("a thread").join().expect("no overflow")
    }

    fn sent_for(body: &str) -> Vec<String> {
        let script = crate::workflow_parse::instrument(body).expect("a body the launch step reads").script;
        let setup = json!({"source": script.body, "functions": script.functions, "lowered": script.lowered, "tails": script.tails, "hasArgs": false, "args": null, "budgetTotal": null, "check": false}).to_string();
        let (sent, _) = boa::tests::sent_for_setup(setup.clone());
        #[cfg(target_os = "macos")]
        assert_eq!(native_sent_for(&setup), sent, "the engines answer differently for {body:?}");
        sent
    }

    #[cfg(target_os = "macos")]
    const NATIVE_SENT: &str = "workflow-native-sent ";

    #[cfg(target_os = "macos")]
    fn native_sent_for(setup: &str) -> Vec<String> {
        use std::io::Write as _;
        let mut child = std::process::Command::new(std::env::current_exe().expect("the test binary"))
            .args(["--exact", "workflow_js::tests::native_entry", "--ignored", "--nocapture", "--quiet"])
            .env_clear().envs(helper_environment()).env("__WORKFLOW_NATIVE_TEST", "1")
            .stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::inherit())
            .spawn().expect("the test binary starts");
        child.stdin.take().expect("its input").write_all(setup.as_bytes()).expect("the setup is written");
        let output = child.wait_with_output().expect("the test binary ends");
        let stdout = String::from_utf8_lossy(&output.stdout);
        let answer = stdout.lines().find_map(|line| line.strip_prefix(NATIVE_SENT)).unwrap_or_else(|| panic!("no answer ({}): {stdout}", output.status));
        serde_json::from_str(answer).expect("the messages")
    }

    #[cfg(target_os = "macos")]
    #[test]
    #[ignore = "the JavaScriptCore side of the engine comparisons, started by them"]
    fn native_entry() {
        use std::io::{Read as _, Write as _};
        if crate::runtime_env::var_os("__WORKFLOW_NATIVE_TEST").is_none() { return; }
        let mut setup = String::new();
        std::io::stdin().read_to_string(&mut setup).expect("the setup");
        let sent = std::thread::Builder::new().stack_size(8 * 1024 * 1024)
            .spawn(move || native::tests::sent_for_setup(setup)).expect("an engine thread").join().expect("the engine ran");
        let mut stdout = std::io::stdout().lock();
        writeln!(stdout, "{NATIVE_SENT}{}", serde_json::to_string(&sent).expect("the messages")).and_then(|_| stdout.flush()).expect("the answer is written");
        std::process::exit(0);
    }

    fn result(body: &str) -> Value {
        serde_json::from_str(sent_for(body).last().expect("a last message")).expect("a JSON message")
    }

    fn logged(sent: &[String]) -> Vec<String> {
        sent.iter()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .filter(|call| call["operation"] == "log")
            .map(|call| call["args"][0].as_str().unwrap_or_default().to_string())
            .collect()
    }

    #[test]
    fn values_handed_back_past_their_nesting_cap_are_refused_with_the_cap_named() {
        let sent = sent_for("let deep = 1\nfor (let i = 0; i < 28001; i++) deep = {a: deep}\nreturn deep");
        let last: Value = serde_json::from_str(sent.last().unwrap()).unwrap();
        assert_eq!(last["type"], "error");
        assert!(last["error"].as_str().unwrap().starts_with("Error: nesting deeper than 28000 levels is not supported"), "{last}");
        let sent = sent_for("let deep = 1\nfor (let i = 0; i < 28000; i++) deep = {a: deep}\nreturn deep");
        let last = sent.last().unwrap();
        assert!(last.starts_with("{\"type\":\"result\",\"value\":{\"a\":"), "{}", &last[..80.min(last.len())]);
        assert_eq!(last.matches("{\"a\":").count(), 28000);
        let sent = sent_for(concat!(
            "let deep = 1\nfor (let i = 0; i < 100001; i++) deep = {a: deep}\n",
            "const said = []\n",
            "try { await agent(deep) } catch (error) { said.push(error.message) }\n",
            "try { await agent('p', {list: new Array(4097).fill(0)}) } catch (error) { said.push(error.message) }\n",
            "return said",
        ));
        assert_eq!(sent.len(), 1, "no call left: {sent:?}");
        let last: Value = serde_json::from_str(&sent[0]).unwrap();
        assert_eq!(last["value"], json!([
            "nesting deeper than 100000 levels is not supported",
            "array length 4097 exceeds the maximum of 4096 supported across the workflow VM boundary",
        ]));
    }

    #[test]
    fn console_lines_show_json_through_the_copy_and_log_takes_one_value() {
        let sent = sent_for(concat!(
            "const shared = {n: 1}\n",
            "console.log({kept: [1, () => 2], f() {}, s: shared, t: shared}, 'and', undefined, 2)\n",
            "console.warn(new Array(5000).fill(0))\n",
            "console.error(new Map(), function named() {})\n",
            "log({a: 1})\nlog('text', 'dropped')\nlog(3)\n",
            "return 1",
        ));
        assert_eq!(logged(&sent), [
            "{\"kept\":[1,null],\"s\":{\"n\":1},\"t\":{\"n\":1}} and  2",
            "[warn] [object: array exceeds the 4096-element logging cap]",
            "[error] [object Map] function named() {}",
            "[object]",
            "text",
            "3",
        ]);
    }

    #[test]
    fn json_parse_fails_with_javascriptcores_messages_and_reads_what_boa_refuses() {
        let value = result(concat!(
            "const said = []\n",
            "for (const text of ['{', '{\"a\":1,}', '', '[1,]', 'tru', \"'x'\", '[1 2]', '\"abc', '01', '1.', '-', '\"\\\\x\"', '{\"a\":}', '\"\\\\u12\"', '\"\\\\u00zz\"', '@', '1e', '[1e]', '{\"a\" 1}', '.5', '=']) {\n",
            "  try { JSON.parse(text); said.push('parsed') } catch (error) { said.push(`${error.name}: ${error.message}`) }\n",
            "}\n",
            "said.push(JSON.stringify(JSON.parse('[1e400,-1e400,1e-400,\"\\\\ud800\"]')))\n",
            "said.push(JSON.stringify(Object.keys(JSON.parse('{\"__proto__\":[1],\"b\":2}'))))\n",
            "let deep = JSON.parse('['.repeat(5000) + ']'.repeat(5000)), depth = 0\n",
            "while (deep.length) { deep = deep[0]; depth++ }\n",
            "said.push(depth)\n",
            "said.push(JSON.stringify(JSON.parse('[1,{\"a\":\"x\"}]', function (key, value, context) { return typeof value === 'object' ? value : [key, value, context.source] })))\n",
            "return said",
        ));
        assert_eq!(value["value"], serde_json::json!([
            "SyntaxError: JSON Parse error: Expected '}'",
            "SyntaxError: JSON Parse error: Property name must be a string literal",
            "SyntaxError: JSON Parse error: Unexpected EOF",
            "SyntaxError: JSON Parse error: Unexpected comma at the end of array expression",
            "SyntaxError: JSON Parse error: Unexpected identifier \"tru\"",
            "SyntaxError: JSON Parse error: Single quotes (') are not allowed in JSON",
            "SyntaxError: JSON Parse error: Expected ']'",
            "SyntaxError: JSON Parse error: Unterminated string",
            "SyntaxError: JSON Parse error: Unable to parse JSON string",
            "SyntaxError: JSON Parse error: Invalid digits after decimal point",
            "SyntaxError: JSON Parse error: Invalid number",
            "SyntaxError: JSON Parse error: Invalid escape character x",
            "SyntaxError: JSON Parse error: Unexpected token '}'",
            "SyntaxError: JSON Parse error: \\u must be followed by 4 hex digits",
            "SyntaxError: JSON Parse error: \"\\u00zz\" is not a valid unicode escape",
            "SyntaxError: JSON Parse error: Unrecognized token '@'",
            "SyntaxError: JSON Parse error: Unable to parse JSON string",
            "SyntaxError: JSON Parse error: Expected ']'",
            "SyntaxError: JSON Parse error: Expected ':' before value in object property definition",
            "SyntaxError: JSON Parse error: Unexpected token '.'",
            "SyntaxError: JSON Parse error: Unexpected token '='",
            "[null,null,0,\"\\ud800\"]",
            "[\"__proto__\",\"b\"]",
            4999,
            "[[\"0\",1,\"1\"],{\"a\":[\"a\",\"x\",\"\\\"x\\\"\"]}]",
        ]));
    }

    #[test]
    fn a_json_parse_failure_is_reported_from_its_native_frame() {
        let value = result("const f = () => JSON.parse('{')\nf()");
        assert_eq!(value["type"], "error");
        assert_eq!(value["error"], "SyntaxError: JSON Parse error: Expected '}'\n    at parse (native)\n    at <anonymous> (workflow.js:3:2)\n    at workflow.js:4:1259\n    at runInContext (native)\n    at Pr (/$bunfs/root/chunk-s7y0pmag.js:95:5519)");
    }

    #[test]
    fn numbers_and_dates_show_in_the_references_locale_and_zone() {
        let value = result(concat!(
            "return [(1234567.891).toLocaleString(), (1.0005).toLocaleString(), (-0).toLocaleString(), (1e21).toLocaleString(), (Infinity).toLocaleString(), (-1234567n).toLocaleString(),\n",
            "  new Date(Date.UTC(2020, 0, 15, 13, 45, 30)).toLocaleString(), new Date(Date.UTC(2020, 0, 15, 0, 5)).toLocaleTimeString(), new Date(Date.UTC(-50, 0, 1)).toLocaleDateString(), new Date(NaN).toLocaleString(),\n",
            "  new Date(Date.UTC(2020, 0, 15, 13, 45, 30)).toString(), new Date(0).getTimezoneOffset(), String(new Date(Date.UTC(2020, 0, 15))), new Date(Date.UTC(2020, 0, 15, 13, 45, 30)).toTimeString()]",
        ));
        assert_eq!(value["value"], serde_json::json!([
            "1,234,567.891", "1.001", "-0", "1,000,000,000,000,000,000,000", "\u{221e}", "-1,234,567",
            "1/15/2020, 1:45:30 PM", "12:05:00 AM", "1/1/51", "Invalid Date",
            "Wed Jan 15 2020 13:45:30 GMT+0000 (Coordinated Universal Time)", 0, "Wed Jan 15 2020 00:00:00 GMT+0000 (Coordinated Universal Time)", "13:45:30 GMT+0000 (Coordinated Universal Time)",
        ]));
    }

    #[test]
    fn code_from_strings_is_refused_as_in_the_references_context() {
        let value = result(concat!(
            "const said = []\n",
            "for (const make of [() => eval('1'), () => (0, eval)('1'), () => Function('return 1'), () => new (Object.getPrototypeOf(async () => {}).constructor)('1')]) {\n",
            "  try { make(); said.push('ran') } catch (error) { said.push(`${error.name}: ${error.message}`) }\n",
            "}\n",
            "return said",
        ));
        assert_eq!(value["value"], serde_json::json!(vec!["EvalError: Code generation from strings disallowed for this context"; 4]));
    }

    #[test]
    fn failure_frames_are_the_references_on_either_engine() {
        let error = |body: &str| result(body)["error"].as_str().expect("a failure").to_owned();
        assert_eq!(
            error("function inner() { throw new Error('inner') }\nfunction mid() { return inner() }\nconst outer = () => mid()\nouter()\nreturn 1"),
            "Error: inner\n    at inner (workflow.js:2:26)\n    at <anonymous> (workflow.js:5:6)\n    at workflow.js:7:1259\n    at runInContext (native)\n    at Pr (/$bunfs/root/chunk-s7y0pmag.js:95:5519)",
        );
        assert_eq!(
            error("class K { constructor() { throw new TypeError('ctor') } }\nfunction make() { const k = new K(); return k }\nmake()"),
            "TypeError: ctor\n    at new K (workflow.js:2:33)\n    at make (workflow.js:3:29)\n    at <anonymous> (workflow.js:4:5)\n    at workflow.js:5:1259\n    at runInContext (native)",
        );
        assert_eq!(
            error("const list = [1, 2]\nconst twice = () => list.map(x => { if (x === 2) throw new RangeError('map'); return x * 2 })\ntwice()"),
            "RangeError: map\n    at <anonymous> (workflow.js:3:56)\n    at map (native)\n    at <anonymous> (workflow.js:4:6)\n    at workflow.js:5:1259\n    at runInContext (native)",
        );
    }

    #[test]
    #[ignore = "the workflow helper's entry, started by the tests below"]
    fn helper_entry() {
        if crate::runtime_env::var_os("__WORKFLOW_HELPER_TEST").is_some() { std::process::exit(helper_main()); }
    }

    struct Recording(std::sync::Mutex<Vec<(String, Vec<Value>)>>);
    impl WorkflowJsHost for Recording {
        fn call(&self, operation: &str, args: Vec<Value>, _: Arc<AtomicBool>) -> Pin<Box<dyn Future<Output = std::result::Result<Value, String>> + Send + '_>> {
            self.0.lock().unwrap().push((operation.to_owned(), args.clone()));
            let answer = match operation {
                "agent" => Ok(json!({"said": args.first().cloned().unwrap_or(Value::Null)})),
                "spent" => Ok(json!(7)),
                _ => Ok(Value::Null),
            };
            Box::pin(async move { answer })
        }
    }

    #[cfg(not(windows))]
    #[tokio::test]
    async fn a_workflow_runs_in_the_confined_helper_and_calls_back_to_its_host() {
        let source = concat!(
            "export const meta = {name: 'probe', description: 'probe'}\n",
            "const [a, b] = await parallel([() => agent('one'), () => agent('two')])\n",
            "phase('done')\n",
            "console.log(a.said, (1234.5).toLocaleString())\n",
            "let parsed; try { JSON.parse('{') } catch (error) { parsed = error.message }\n",
            "return {a, b, spent: budget.spent(), parsed, args}",
        );
        let cancelled = Arc::new(AtomicBool::new(false));
        let script = compile(source, cancelled.clone()).await.expect("the helper checks the script").expect("the script compiles");
        let host = Arc::new(Recording(std::sync::Mutex::new(Vec::new())));
        let value = execute(&script, Some(json!({"k": 1})), Some(100), host.clone(), cancelled).await.expect("the script runs");
        assert_eq!(value, Some(json!({"a": {"said": "one"}, "b": {"said": "two"}, "spent": 7, "parsed": "JSON Parse error: Expected '}'", "args": {"k": 1}})));
        let calls = host.0.lock().unwrap().clone();
        let operations: Vec<_> = calls.iter().map(|(operation, _)| operation.as_str()).collect();
        assert_eq!(operations, ["agent", "agent", "phase", "log", "spent"]);
        assert_eq!(calls[3].1, [json!("one 1,234.5")]);
    }

    #[cfg(not(windows))]
    #[tokio::test]
    async fn the_helpers_check_refuses_a_body_the_engine_cannot_compile() {
        let refused = compile("export const meta = {name: 'probe', description: 'probe'}\nexport const x = 1\nreturn x", Arc::new(AtomicBool::new(false))).await.expect("the helper answers");
        assert!(matches!(&refused, Err(message) if message.starts_with("SyntaxError: ")), "{:?}", refused.as_ref().err());
    }

    #[test]
    fn a_helper_message_nested_30000_levels_is_read_and_written_back_whole() {
        let line = format!("{{\"type\":\"call\",\"id\":1,\"operation\":\"agent\",\"args\":[\"p\",{}1{}]}}", "{\"a\":".repeat(30_000), "}".repeat(30_000));
        let (depth, same) = on_run_stack(move || {
            let message = read_deep(format!("{line}\n").as_bytes()).expect("a 30000-level argument is read");
            let (mut depth, mut at) = (0, &message["args"][1]);
            while let Some(inner) = at.get("a") { depth += 1; at = inner; }
            (depth, message.clone().to_string() == line)
        });
        assert_eq!((depth, same), (30_000, true));
    }

    #[test]
    fn a_message_at_the_boundary_cap_is_read_and_one_level_more_is_refused() {
        let (read, refused) = on_run_stack(|| {
            let at_cap = format!("{}{}", "[".repeat(MAX_MESSAGE_DEPTH), "]".repeat(MAX_MESSAGE_DEPTH));
            let read = read_deep(at_cap.as_bytes()).map(|value| value.to_string() == at_cap);
            let past = format!("{}{}", "[".repeat(MAX_MESSAGE_DEPTH + 1), "]".repeat(MAX_MESSAGE_DEPTH + 1));
            (read.ok(), read_deep(past.as_bytes()).err().map(|error| error.to_string()))
        });
        assert_eq!(read, Some(true));
        assert_eq!(refused.as_deref(), Some("workflow value nests deeper than 100002 levels"));
    }
}
