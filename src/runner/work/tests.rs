use super::*;
use serde_json::json;
use std::path::{Path, PathBuf};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

#[derive(Clone, Debug)]
struct Seen {
    method: String,
    path: String,
    body: Value,
}

type Route = dyn Fn(&str, &str, &Value, usize) -> (u16, Value) + Send + Sync;

struct Fake {
    base: String,
    seen: Arc<Mutex<Vec<Seen>>>,
}

impl Fake {
    async fn start(route: Box<Route>) -> Fake {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
        let seen: Arc<Mutex<Vec<Seen>>> = Arc::default();
        let route: Arc<Route> = Arc::from(route);
        let log = seen.clone();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let (route, log) = (route.clone(), log.clone());
                tokio::spawn(async move {
                    let mut buffer = Vec::new();
                    let mut chunk = [0u8; 4096];
                    let head_end = loop {
                        let Ok(n) = stream.read(&mut chunk).await else { return };
                        if n == 0 {
                            return;
                        }
                        buffer.extend_from_slice(&chunk[..n]);
                        if let Some(at) = buffer.windows(4).position(|w| w == b"\r\n\r\n") {
                            break at + 4;
                        }
                    };
                    let head = String::from_utf8_lossy(&buffer[..head_end]).into_owned();
                    let length = head
                        .lines()
                        .find_map(|line| line.to_ascii_lowercase().strip_prefix("content-length:").map(|v| v.trim().parse::<usize>().unwrap_or(0)))
                        .unwrap_or(0);
                    while buffer.len() < head_end + length {
                        let Ok(n) = stream.read(&mut chunk).await else { return };
                        if n == 0 {
                            break;
                        }
                        buffer.extend_from_slice(&chunk[..n]);
                    }
                    let mut first = head.lines().next().unwrap_or("").split(' ');
                    let method = first.next().unwrap_or("").to_string();
                    let path = first.next().unwrap_or("").to_string();
                    let body: Value = serde_json::from_slice(&buffer[head_end..(head_end + length).min(buffer.len())]).unwrap_or(Value::Null);
                    let earlier = {
                        let mut log = log.lock().unwrap();
                        let earlier = log.iter().filter(|s| s.path == path).count();
                        log.push(Seen { method: method.clone(), path: path.clone(), body: body.clone() });
                        earlier
                    };
                    let (status, answer) = route(&method, &path, &body, earlier);
                    let text = answer.to_string();
                    let reply = format!("HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{text}", text.len());
                    let _ = stream.write_all(reply.as_bytes()).await;
                    let _ = stream.shutdown().await;
                });
            }
        });
        Fake { base, seen }
    }

    fn seen(&self) -> Vec<Seen> {
        self.seen.lock().unwrap().clone()
    }

    fn paths(&self) -> Vec<String> {
        self.seen().into_iter().map(|s| format!("{} {}", s.method, s.path)).collect()
    }
}

fn scratch(name: &str) -> PathBuf {
    crate::util::test_kit::scratch(&format!("claude-runner-{name}"))
}

fn child_script(dir: &Path, body: &str) -> String {
    use std::os::unix::fs::PermissionsExt;
    let path = dir.join("fake-claude");
    let script = format!("#!/bin/sh\nout=\"{}\"\nfor a in \"$@\"; do printf '%s\\n' \"$a\"; done > \"$out/args\"\nenv > \"$out/env\"\n{body}\n", dir.display());
    std::fs::write(&path, script).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path.to_string_lossy().into_owned()
}

fn settings(base_dir: &Path, exec: String, hooks: Option<String>) -> session::Config {
    session::Config {
        git_reply: Default::default(),
        capacity: 1,
        base_dir: base_dir.to_string_lossy().into_owned(),
        exec_path: exec,
        exec_args: Vec::new(),
        own_binary: false,
        use_anthropic_gh: crate::runner::options::Gh::Off,
        use_anthropic_git_proxy: false,
        git_proxy: None,
        configure_git: None,
        hooks_dir: hooks,
        git_ssh_rewrite_hosts: Vec::new(),
        git_host_rewrites: Vec::new(),
        trust_workspace: false,
        remove_session_state: false,
        push_outcome_on_release: None,
        diff_finds_nested_repository: false,
        start_dirs: Vec::new(),
        repository_folders: Vec::new(),
        checkout_hook_timeout_ms: 1_800_000.0,
        post_session_hook_timeout_ms: 60_000.0,
        stop_grace_ms: 2000.0,
        max_lifetime_ms: 0.0,
        max_lifetime_grace_ms: 900_000.0,
        startup_timeout_ms: 900_000.0,
        post_turn_settle_ms: 50.0,
        debug_token_dir: None,
        health_port: 0,
        health: None,
        host_snapshot: None,
    }
}

async fn serve_against(fake: &Fake, settings: session::Config, log: &Log) {
    serve_retiring(fake, settings, log, 0.0).await;
}

async fn serve_retiring(fake: &Fake, settings: session::Config, log: &Log, retire_at_ms: f64) {
    serve_with(fake, settings, log, |serve| serve.retire_at_ms = retire_at_ms).await;
}

fn release_settings() -> clock::Settings {
    clock::Settings {
        idle_ms: 0.0,
        startup_ms: 900_000.0,
        hold_file: None,
        max_hold_ms: clock::MAX_HOLD_MS,
        hold_recheck_ms: clock::HOLD_RECHECK_MS,
        hold_look_ms: clock::HOLD_LOOK_MS,
        retry_ms: clock::RELEASE_RETRY_MS,
        deferred_grace_ms: clock::DEFERRED_GRACE_MS,
    }
}

async fn serve_with(fake: &Fake, settings: session::Config, log: &Log, tweak: impl FnOnce(&mut Serve)) {
    let debug_log = log.clone();
    let api = Arc::new(Api::new(&fake.base, Vec::new(), Box::new(move |line| debug_log.debug(line))));
    let capacity = settings.capacity;
    let mut config = Serve {
        api,
        runner_id: "runner_1".into(),
        token: Arc::new(Mutex::new("runner-token".into())),
        session: Arc::new(settings),
        log: log.clone(),
        capacity,
        started_from_work_order: false,
        drain_grace_ms: 0.0,
        idle_shutdown_ms: 0.0,
        drain_budget_ms: 82_000.0,
        drain_marker: None,
        budget_line: String::new(),
        poll_interval_override_ms: Some(30),
        health: None,
        session_order_issued_at: None,
        retire_at_ms: 0.0,
        release: release_settings(),
        drain_wait_ms: 0.0,
        defer_ms: 0.0,
        defer_line: None,
        idle_explicit: false,
        ceiling_grace_ms_override: None,
        test_signals: None,
    };
    tweak(&mut config);
    if tokio::time::timeout(Duration::from_secs(60), serve(config, false)).await.is_err() {
        panic!("the loop did not end: {:#?}", log.lines());
    }
}

fn lease() -> String {
    (chrono::Utc::now() + chrono::Duration::seconds(60)).format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string()
}

fn one_session(id: &'static str, remote: Value) -> Box<Route> {
    Box::new(move |method, path, _body, _earlier| {
        let runner = "/v1/code/runners/self-hosted";
        if path == format!("{runner}/runners/runner_1/poll") {
            return (200, json!({"assignment_ids": [id], "lease_expires_at": lease()}));
        }
        if path == format!("{runner}/sessions/{id}/token") {
            return (200, json!({"session_token": "session-token"}));
        }
        if path == format!("/v1/code/sessions/{id}/remote") && method == "GET" {
            return (200, remote.clone());
        }
        if path == format!("/v1/code/sessions/{id}/worker/register") {
            return (200, json!({"worker_epoch": "1"}));
        }
        if path == format!("{runner}/sessions/{id}/report-failure") {
            return (200, json!({"excluded_count": 0, "stuck": false}));
        }
        (200, json!({}))
    })
}

fn remote_for(base: &str) -> Value {
    json!({
        "api_base_url": base,
        "sources": [],
        "push_targets": [],
        "claude_code_args": {"model": "claude-haiku", "print": "yes", "system-prompt": "Be brief."},
        "environment_variables": {"FROM_SERVER": "1", "SELF_HOSTED_RUNNER_ENVIRONMENT_SECRET": "leak", "CLAUDE_CODE_ACCOUNT_UUID": "acct"},
        "inference_auth": {"access_token": "inference-token", "expires_in_seconds": 3600},
    })
}

async fn fake_with_session(id: &'static str) -> Fake {
    let base_cell: Arc<Mutex<String>> = Arc::default();
    let cell = base_cell.clone();
    let fake = Fake::start(Box::new(move |method, path, body, earlier| {
        let base = cell.lock().unwrap().clone();
        one_session(id, remote_for(&base))(method, path, body, earlier)
    }))
    .await;
    *base_cell.lock().unwrap() = fake.base.clone();
    fake
}

#[test]
fn descriptor_pressure_pauses_only_when_open_files_are_exhausted() {
    for errno in [libc::EMFILE, libc::ENFILE] {
        assert!(descriptor_pressure(Err(std::io::Error::from_raw_os_error(errno))));
    }
    assert!(!descriptor_pressure(Err(std::io::Error::from_raw_os_error(libc::ENOENT))));
    assert!(!descriptor_pressure(std::fs::File::open("/dev/null")));
}

#[tokio::test]
async fn an_assigned_session_runs_its_child_with_the_reference_flags_and_environment() {
    let dir = scratch("serve-ok");
    let fake = fake_with_session("cse_ok").await;
    let log = Log::quiet();
    serve_against(&fake, settings(&dir, child_script(&dir, "exit 0"), None), &log).await;

    let paths = fake.paths();
    let order = [
        "POST /v1/code/runners/self-hosted/runners/runner_1/poll",
        "POST /v1/code/runners/self-hosted/sessions/cse_ok/token",
        "GET /v1/code/sessions/cse_ok/remote",
        "POST /v1/code/sessions/cse_ok/worker/register",
        "PUT /v1/code/sessions/cse_ok/worker",
        "POST /v1/code/runners/self-hosted/deregister",
    ];
    let mut at = 0;
    for step in order {
        at += paths[at..].iter().position(|p| p == step).unwrap_or_else(|| panic!("{step} missing from {paths:?}"));
    }
    assert!(!paths.iter().any(|p| p.contains("report-failure")));
    let deregister = fake.seen().into_iter().find(|s| s.path.ends_with("/deregister")).unwrap();
    assert_eq!(deregister.body, json!({}));
    let worker = fake.seen().into_iter().find(|s| s.method == "PUT").unwrap();
    assert_eq!(worker.body, json!({"worker_epoch": 1}));

    let args: Vec<String> = std::fs::read_to_string(dir.join("args")).unwrap().lines().map(str::to_string).collect();
    let url = format!("{}/v1/code/sessions/cse_ok", fake.base);
    let config_dir = dir.join("_sessions").join("cse_ok.claude-config");
    assert_eq!(
        args,
        [
            "--print".to_string(),
            "--sdk-url".into(),
            url.clone(),
            "--input-format".into(),
            "stream-json".into(),
            "--output-format".into(),
            "stream-json".into(),
            "--replay-user-messages".into(),
            format!("--resume={url}"),
            "--debug-file".into(),
            config_dir.join("claude-code-debug.txt").to_string_lossy().into_owned(),
            "--system-prompt-file".into(),
            config_dir.join("remote-system-prompt.txt").to_string_lossy().into_owned(),
            "--model".into(),
            "claude-haiku".into(),
        ]
    );
    assert_eq!(std::fs::read_to_string(config_dir.join("remote-system-prompt.txt")).unwrap(), "Be brief.");
    let env = std::fs::read_to_string(dir.join("env")).unwrap();
    for expected in [
        "CLAUDE_CODE_ENVIRONMENT_KIND=byoc",
        "CLAUDE_CODE_REMOTE=true",
        "CLAUDE_CODE_REMOTE_ENVIRONMENT_TYPE=self_hosted",
        "CLAUDE_CODE_WORKER_EPOCH=1",
        "CLAUDE_CODE_SESSION_ACCESS_TOKEN=session-token",
        "CLAUDE_CODE_OAUTH_TOKEN=inference-token",
        "CLAUDE_CODE_USE_CCR_V2=1",
        "CLAUDE_RUNNER_ACTIVITY_FD=3",
        "CLAUDE_CODE_REMOTE_SESSION_ID=cse_ok",
        "CLAUDE_CODE_IGNORE_PERSISTED_TRUST=1",
        "CLAUDE_CODE_ACCOUNT_UUID=acct",
        "FROM_SERVER=1",
        "DISABLE_AUTOUPDATER=1",
    ] {
        assert!(env.lines().any(|line| line == expected), "{expected} missing");
    }
    assert!(env.lines().any(|line| line == format!("ANTHROPIC_BASE_URL={}", fake.base)));
    for key in ["SESSION_INGRESS_URL", "CLAUDE_RUNNER_API_BASE_URL", "CLAUDE_CODE_RUNNER_FORWARDER_ORIGIN"] {
        assert!(env.lines().any(|line| line == format!("{key}={}", fake.base)));
    }
    assert!(env.lines().any(|line| line == format!("CLAUDE_CONFIG_DIR={}", config_dir.display())));
    assert!(env.lines().any(|line| line == format!("CLAUDE_SESSION_INGRESS_TOKEN_FILE={}", config_dir.join(".session_ingress_token.e1").display())));
    assert!(!env.contains("SELF_HOSTED_RUNNER_ENVIRONMENT_SECRET"));

    let lines = log.lines();
    for expected in [
        "Picked up session cse_ok (1/1 active)",
        "Session cse_ok finished: completed",
        "[runner:exit] account workload drained \u{2014} exiting (grace=0, no re-poll). Orchestrator will restart.",
        "[runner:exit] Deregistered",
    ] {
        assert!(lines.iter().any(|l| l == expected), "{expected:?} not in {lines:#?}");
    }
    assert!(lines.iter().any(|l| l.starts_with(r#"[runner:session] cse_ok ended before it had initialized, in the step "launch": connect "#)));
    assert!(lines.iter().any(|l| l.starts_with("[runner:session] cse_ok child exited pid=") && l.ends_with("code=0 (completed)")));
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_failed_child_is_posted_to_the_session_and_reported_to_the_service() {
    let dir = scratch("serve-failed");
    let fake = fake_with_session("cse_bad").await;
    let log = Log::quiet();
    serve_against(&fake, settings(&dir, child_script(&dir, "echo boom >&2\nexit 3"), None), &log).await;
    for _ in 0..100 {
        if fake.paths().iter().any(|p| p.ends_with("/report-failure")) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let seen = fake.seen();
    let events = seen.iter().find(|s| s.path == "/v1/code/sessions/cse_bad/worker/events").expect("failure result posted");
    assert_eq!(events.body["worker_epoch"], json!(1));
    let result = &events.body["events"][1]["payload"];
    assert_eq!(result["subtype"], "error_during_execution");
    assert_eq!(result["runner_exit"], json!({"phase": "run", "exit_code": 3, "signal": null}));
    let text = events.body["events"][0]["payload"]["message"]["content"][0]["text"].as_str().unwrap();
    assert!(text.starts_with("The session process exited with code 3. You can try again by sending a new message or starting a new session.\n\nLast output before exit:\n"));
    assert!(text.ends_with("boom"));
    let report = seen.iter().find(|s| s.path.ends_with("/sessions/cse_bad/report-failure")).expect("failure reported");
    assert_eq!(report.body, json!({"reason": "child exited 3: boom", "failure_kind": "SESSION_FAILURE_KIND_RUNNER_CRASH"}));
    tokio::time::sleep(Duration::from_millis(50)).await;
    let lines = log.lines();
    assert!(lines.iter().any(|l| l == "Session cse_bad finished: failed \u{2014} reason: child exited 3: boom"), "{lines:#?}");
    assert!(lines.iter().any(|l| l == "[runner:session] cse_bad failure reported \u{b7} excluded_count=0 stuck=false"), "{lines:#?}");
    assert!(lines.iter().any(|l| l.starts_with("[runner:session] cse_bad failed \u{2014} child debug log preserved at ")));
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_session_the_server_takes_back_is_stopped_without_a_failure_report() {
    let dir = scratch("serve-deassign");
    let base_cell: Arc<Mutex<String>> = Arc::default();
    let cell = base_cell.clone();
    let started = Arc::new(AtomicBool::new(false));
    let marker = started.clone();
    let child_dir = dir.clone();
    let fake = Fake::start(Box::new(move |method, path, body, earlier| {
        if path.ends_with("/runners/runner_1/poll") {
            let running = child_dir.join("args").exists();
            if running {
                marker.store(true, Ordering::SeqCst);
            }
            let ids: Vec<&str> = if running { Vec::new() } else { vec!["cse_gone"] };
            return (200, json!({"assignment_ids": ids, "lease_expires_at": lease()}));
        }
        let base = cell.lock().unwrap().clone();
        one_session("cse_gone", remote_for(&base))(method, path, body, earlier + 1)
    }))
    .await;
    *base_cell.lock().unwrap() = fake.base.clone();
    let log = Log::quiet();
    serve_against(&fake, settings(&dir, child_script(&dir, "trap 'exit 143' TERM\nsleep 30 &\nwait"), None), &log).await;
    assert!(started.load(Ordering::SeqCst));
    let lines = log.lines();
    assert!(lines.iter().any(|l| l == "[runner:session] cse_gone deassigned by server (deleted/archived/requeued) \u{2014} aborting child"), "{lines:#?}");
    assert!(lines.iter().any(|l| l.starts_with("[runner:session] cse_gone child exited pid=") && l.ends_with("(interrupted \u{2014} we asked)")), "{lines:#?}");
    assert!(lines.iter().any(|l| l.starts_with("Session cse_gone finished: interrupted")), "{lines:#?}");
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!fake.paths().iter().any(|p| p.contains("report-failure")));
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_checkout_hook_that_exits_108_fails_the_session_for_good() {
    use std::os::unix::fs::PermissionsExt;
    let dir = scratch("serve-hook108");
    let hooks = dir.join("hooks");
    std::fs::create_dir_all(&hooks).unwrap();
    std::fs::write(hooks.join("checkout"), "#!/bin/sh\necho \"no runner can take $CLAUDE_RUNNER_REPO_URL\" >&2\nexit 108\n").unwrap();
    std::fs::set_permissions(hooks.join("checkout"), std::fs::Permissions::from_mode(0o755)).unwrap();
    let base_cell: Arc<Mutex<String>> = Arc::default();
    let cell = base_cell.clone();
    let fake = Fake::start(Box::new(move |method, path, body, earlier| {
        let base = cell.lock().unwrap().clone();
        let mut remote = remote_for(&base);
        remote["sources"] = json!([{"type": "git_repository", "url": "https://github.com/acme/web"}]);
        one_session("cse_hook", remote)(method, path, body, earlier)
    }))
    .await;
    *base_cell.lock().unwrap() = fake.base.clone();
    let log = Log::quiet();
    serve_against(&fake, settings(&dir, child_script(&dir, "exit 0"), Some(hooks.to_string_lossy().into_owned())), &log).await;
    for _ in 0..100 {
        if fake.paths().iter().any(|p| p.ends_with("/report-failure")) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(!dir.join("args").exists(), "the child must not start");
    let seen = fake.seen();
    let report = seen.iter().find(|s| s.path.ends_with("/report-failure")).expect("reported");
    assert_eq!(report.body["setup_failure_kind"], "SETUP_FAILURE_KIND_CHECKOUT_HOOK_TERMINAL");
    assert!(report.body["reason"].as_str().unwrap().starts_with("setup threw: checkout hook failed (exit 108): no runner can take https://github.com/acme/web"));
    let events = seen.iter().find(|s| s.path.ends_with("/worker/events")).expect("failure posted");
    assert_eq!(events.body["events"][1]["payload"]["runner_exit"], json!({"phase": "setup", "terminal": true, "setup_failure_kind": "SETUP_FAILURE_KIND_CHECKOUT_HOOK_TERMINAL"}));
    let text = events.body["events"][0]["payload"]["message"]["content"][0]["text"].as_str().unwrap();
    assert!(text.starts_with("The session process failed to start. A script of this self-hosted environment refused the session."));
    assert!(log.lines().iter().any(|l| l.starts_with("[runner:hook] checkout https://github.com/acme/web -> ")));
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_session_that_needs_a_tool_server_is_refused_before_its_worker_starts() {
    let dir = scratch("serve-tools-host");
    let base_cell: Arc<Mutex<String>> = Arc::default();
    let cell = base_cell.clone();
    let fake = Fake::start(Box::new(move |method, path, body, earlier| {
        let base = cell.lock().unwrap().clone();
        if path == "/v1/code/runners/self-hosted/sessions/cse_tools/token" {
            return (200, json!({"session_token": "session-token", "tools_host": {"tool_server_hosting": "1", "api_base_url": base, "git_token": ""}}));
        }
        one_session("cse_tools", remote_for(&base))(method, path, body, earlier)
    }))
    .await;
    *base_cell.lock().unwrap() = fake.base.clone();
    let log = Log::quiet();
    serve_against(&fake, settings(&dir, child_script(&dir, "exit 0"), None), &log).await;
    for _ in 0..100 {
        if fake.paths().iter().any(|p| p.ends_with("/report-failure")) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(!dir.join("args").exists(), "the child must not start");
    let paths = fake.paths();
    assert!(!paths.iter().any(|p| p.ends_with("/remote") || p.ends_with("/worker/register")), "{paths:?}");
    let seen = fake.seen();
    let report = seen.iter().find(|s| s.path.ends_with("/report-failure")).expect("reported");
    assert!(report.body["reason"].as_str().unwrap().contains("Session cse_tools needs a tool server, which this runner cannot host"), "{}", report.body);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_tools_host_is_read_as_the_reference_reads_it() {
    use super::super::api::ToolsHost;
    let host = ToolsHost::read(&json!({"tool_server_hosting": 2, "api_base_url": "https://api.example", "cwd": "", "git_token": "g"})).unwrap();
    assert_eq!(host, ToolsHost { api_base_url: "https://api.example".into(), cwd: None, git_token: Some("g".into()) });
    assert!(ToolsHost::read(&json!({"tool_server_hosting": "12", "api_base_url": "x"})).is_some());
    for unreadable in [
        json!({"tool_server_hosting": 0, "api_base_url": "x"}),
        json!({"tool_server_hosting": 1.5, "api_base_url": "x"}),
        json!({"tool_server_hosting": "1a", "api_base_url": "x"}),
        json!({"tool_server_hosting": 1, "api_base_url": ""}),
        json!({"tool_server_hosting": 1, "api_base_url": "x", "git_token": 7}),
        json!("host"),
    ] {
        assert!(ToolsHost::read(&unreadable).is_none(), "{unreadable}");
    }
}

#[tokio::test]
async fn a_revoked_runner_token_ends_the_loop_with_its_fatal_line() {
    let fake = Fake::start(Box::new(|_, path, _, _| {
        if path.ends_with("/poll") {
            return (403, json!({"error": {"type": "permission_error", "message": "runner revoked"}}));
        }
        (200, json!({}))
    }))
    .await;
    let dir = scratch("serve-403");
    let log = Log::quiet();
    serve_against(&fake, settings(&dir, child_script(&dir, "exit 0"), None), &log).await;
    let lines = log.lines();
    assert!(lines.iter().any(|l| l == "[runner:fatal] poll auth failed \u{2014} the server denied access (HTTP 403): runner revoked. Draining and exiting for clean restart."), "{lines:#?}");
    assert!(fake.paths().last().unwrap().ends_with("/deregister"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_runner_record_gone_three_times_ends_the_loop() {
    let fake = Fake::start(Box::new(|_, path, _, _| if path.ends_with("/poll") { (404, Value::Null) } else { (200, json!({})) })).await;
    let dir = scratch("serve-404");
    let log = Log::quiet();
    serve_against(&fake, settings(&dir, child_script(&dir, "exit 0"), None), &log).await;
    let lines = log.lines();
    assert!(lines.iter().any(|l| l.starts_with("Poll failed: PollWork: Not found (404). The resource may not exist. \u{2014} confirming 404 (1/3), retrying in ")));
    assert!(lines.iter().any(|l| l == "[runner:fatal] poll returned 404 3\u{d7} \u{2014} runner record gone server-side. Draining and exiting for clean restart."), "{lines:#?}");
    assert_eq!(fake.paths().iter().filter(|p| p.ends_with("/poll")).count(), 3);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn remove_session_state_deletes_the_sessions_folders_when_it_ends() {
    let dir = scratch("serve-remove");
    let fake = fake_with_session("cse_rm").await;
    let log = Log::quiet();
    let mut config = settings(&dir, child_script(&dir, "exit 0"), None);
    config.remove_session_state = true;
    serve_against(&fake, config, &log).await;
    assert!(dir.join("args").exists(), "the child ran");
    assert!(!dir.join("_sessions").join("cse_rm").exists());
    assert!(!dir.join("_sessions").join("cse_rm.claude-config").exists());
    assert!(log.lines().iter().any(|l| l.starts_with("[runner:session] cse_rm: --remove-session-state removed (or found absent) 11/11 per-session paths")), "{:#?}", log.lines());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_session_resumed_on_a_new_worker_is_told_its_earlier_work_may_be_gone() {
    let dir = scratch("resume-env");
    let config = settings(&dir, String::new(), None);
    let remote = session::tests_remote(&remote_for("https://api.example"));
    let env = session::tests_child_env("cse_x", &config, &remote, 2);
    let get = |name: &str| env.iter().find(|(n, _)| *n == name).and_then(|(_, v)| v.clone());
    assert_eq!(get("CLAUDE_CODE_WORKER_EPOCH").as_deref(), Some("2"));
    assert_eq!(get("CLAUDE_CODE_RESUME_INTERRUPTED_TURN").as_deref(), Some("1"));
    assert_eq!(get("CLAUDE_CODE_RESUME_SHOWS_CUT_OFF_CALLS").as_deref(), Some("1"));
    assert!(get("CLAUDE_CODE_RESUME_PROMPT").unwrap().starts_with("Continue from where you left off. This session moved to a new runner;"));
    let first = session::tests_child_env("cse_x", &config, &remote, 1);
    assert!(first.iter().any(|(n, v)| *n == "CLAUDE_CODE_RESUME_PROMPT" && v.is_none()));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn polls_follow_the_lease() {
    let from = now_ms();
    let in_a_minute = (chrono::Utc::now() + chrono::Duration::seconds(60)).to_rfc3339();
    let interval = poll_interval(Some(&in_a_minute), from);
    assert!((19_000.0..=20_000.0).contains(&interval), "{interval}");
    assert_eq!(poll_interval(None, from), 20_000.0);
    let soon = (chrono::Utc::now() + chrono::Duration::seconds(3)).to_rfc3339();
    assert_eq!(poll_interval(Some(&soon), from), 5000.0);
    let in_twenty = (chrono::Utc::now() + chrono::Duration::seconds(20)).to_rfc3339();
    let capped = within_lease(20_000.0, Some(&in_twenty), 5000.0);
    assert!((7000.0..=8000.0).contains(&capped), "{capped}");
    assert_eq!(within_lease(20_000.0, None, 5000.0), 20_000.0);
    assert_eq!(pn(3_600_000.0, false, true), "1h");
    assert_eq!(pn(90_000.0, true, false), "1m 30s");
    assert_eq!(pn(59_999.0, false, false), "59s");
}

#[test]
fn the_retire_time_is_whole_seconds_in_the_host_deadline_window() {
    assert_eq!(retire_at_ms(Some("1800000000")), 1_800_000_000_000.0);
    assert_eq!(retire_at_ms(Some(" 1800000000 ")), 1_800_000_000_000.0);
    assert_eq!(retire_at_ms(None), 0.0);
    assert_eq!(retire_at_ms(Some("")), 0.0);
    assert_eq!(retire_at_ms(Some("1800000000.5")), 0.0);
    assert_eq!(retire_at_ms(Some("1800000000000")), 0.0, "milliseconds are past the window");
    assert_eq!(retire_at_ms(Some("soon")), 0.0);
}

#[tokio::test]
async fn a_runner_past_its_retire_time_takes_no_work_and_deregisters_as_retired() {
    let dir = scratch("retire-past");
    let fake = fake_with_session("cse_late").await;
    let log = Log::quiet();
    serve_retiring(&fake, settings(&dir, child_script(&dir, "exit 0"), None), &log, 1_800_000_000_000.0 - 1_000_000_000_000.0).await;
    assert_eq!(fake.paths(), ["POST /v1/code/runners/self-hosted/deregister"]);
    let deregister = fake.seen().into_iter().find(|s| s.path.ends_with("/deregister")).unwrap();
    assert_eq!(deregister.body, json!({"reason": "retire_at"}));
    let lines = log.lines();
    for expected in [
        "[runner:retire] retire time 1995-05-09T06:13:20.000Z is already in the past \u{2014} refusing work and exiting",
        "[runner:retire] retire time reached \u{2014} releasing 0 active session(s), refusing new work; exiting once the slots are empty",
        "[runner:exit] retire time passed and no active sessions \u{2014} exiting before the host kills this runner.",
    ] {
        assert!(lines.iter().any(|l| l == expected), "{expected:?} not in {lines:#?}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn at_the_retire_time_a_starting_session_is_released_and_the_runner_exits() {
    let dir = scratch("retire-running");
    let fake = fake_releasing("cse_run", "1", Vec::new()).await;
    let log = Log::quiet();
    let retire_at = now_ms() + 1500.0;
    serve_retiring(&fake, settings(&dir, child_script(&dir, "sleep 30"), None), &log, retire_at).await;
    let lines = log.lines();
    assert!(lines[0].starts_with("[runner:retire] retire time set for ") && lines[0].ends_with(" \u{2014} sessions will be released and the runner will exit then"), "{lines:#?}");
    let reached = at(&lines, "[runner:retire] retire time reached \u{2014} releasing 1 active session(s), refusing new work; exiting once the slots are empty");
    let idle = at(&lines, "[runner:session] cse_run retire time passed while idle \u{2014} releasing now");
    let releasing = at(&lines, "[runner:session] cse_run retire time passed \u{2014} releasing");
    let parked = at(&lines, "[runner:session] cse_run released after post-session hook \u{2014} parked server-side");
    let exit = at(&lines, "[runner:exit] retire time passed and no active sessions \u{2014} exiting before the host kills this runner.");
    assert!(reached < idle && idle < releasing && releasing < parked && parked < exit, "{lines:#?}");
    assert_eq!(deregister_body(&fake), json!({"reason": "retire_at"}));
    let _ = std::fs::remove_dir_all(&dir);
}

async fn fake_releasing(id: &'static str, epoch: &'static str, released: Vec<bool>) -> Fake {
    let base_cell: Arc<Mutex<String>> = Arc::default();
    let cell = base_cell.clone();
    let answers = Arc::new(Mutex::new(std::collections::VecDeque::from(released)));
    let parked = Arc::new(AtomicBool::new(false));
    let fake = Fake::start(Box::new(move |method, path, body, earlier| {
        if path == format!("/v1/code/runners/self-hosted/sessions/{id}/release") {
            let released = answers.lock().unwrap().pop_front().unwrap_or(true);
            parked.store(released, Ordering::SeqCst);
            return (200, json!({"released": released}));
        }
        if path == "/v1/code/runners/self-hosted/runners/runner_1/poll" && parked.load(Ordering::SeqCst) {
            return (200, json!({"assignment_ids": [], "lease_expires_at": lease()}));
        }
        if path == format!("/v1/code/sessions/{id}/worker/register") {
            return (200, json!({"worker_epoch": epoch}));
        }
        let base = cell.lock().unwrap().clone();
        one_session(id, remote_for(&base))(method, path, body, earlier)
    }))
    .await;
    *base_cell.lock().unwrap() = fake.base.clone();
    fake
}

fn tee(lines: &[&str]) -> String {
    lines.iter().map(|line| format!("printf '%s\\n' '{line}' >&3")).collect::<Vec<_>>().join("\n")
}

const INIT: &str = r#"{"type":"system","subtype":"init","session_id":"s"}"#;
const RESULT: &str = r#"{"type":"result","subtype":"success","is_error":false}"#;
const USER: &str = r#"{"type":"user"}"#;

fn at(lines: &[String], text: &str) -> usize {
    lines.iter().position(|line| line == text).unwrap_or_else(|| panic!("{text:?} not in {lines:#?}"))
}

fn at_shape(lines: &[String], head: &str, tail: &str) -> usize {
    lines.iter().position(|line| line.starts_with(head) && line.ends_with(tail)).unwrap_or_else(|| panic!("{head:?}…{tail:?} not in {lines:#?}"))
}

fn deregister_body(fake: &Fake) -> Value {
    fake.seen().into_iter().find(|seen| seen.path.ends_with("/deregister")).expect("deregistered").body
}

fn released_path(fake: &Fake, id: &str) -> bool {
    fake.paths().iter().any(|path| path == &format!("POST /v1/code/runners/self-hosted/sessions/{id}/release"))
}

async fn line_appears(log: &Log, head: &str) {
    for _ in 0..600 {
        if log.lines().iter().any(|line| line.starts_with(head)) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("{head:?} never logged: {:#?}", log.lines());
}

#[tokio::test]
async fn a_child_that_never_comes_up_is_released_at_the_startup_limit() {
    let dir = scratch("startup-silent");
    let fake = fake_releasing("cse_slow", "1", Vec::new()).await;
    let log = Log::quiet();
    serve_with(&fake, settings(&dir, child_script(&dir, "sleep 30"), None), &log, |serve| serve.release.startup_ms = 1000.0).await;
    let lines = log.lines();
    let armed = at_shape(&lines, "[runner:session] cse_slow idle clock armed (startup): releases in 1s at ", " unless new activity arrives");
    let releasing = at(&lines, "[runner:session] cse_slow no child output for 1s \u{2014} releasing");
    let exited = at_shape(&lines, "[runner:session] cse_slow child exited pid=", "(interrupted \u{2014} we asked)");
    let parked = at(&lines, "[runner:session] cse_slow released after post-session hook \u{2014} parked server-side");
    assert!(armed < releasing && releasing < exited && exited < parked, "{lines:#?}");
    assert!(released_path(&fake, "cse_slow"));
    assert!(!fake.paths().iter().any(|p| p.contains("report-failure")), "a released session is no failure");
    assert_eq!(deregister_body(&fake), json!({"reason": "idle_release"}));
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_turn_begun_before_init_is_released_after_the_startup_limit_of_silence() {
    let dir = scratch("startup-watchdog");
    let fake = fake_releasing("cse_hang", "1", Vec::new()).await;
    let log = Log::quiet();
    let script = format!("{}\nsleep 30", tee(&[r#"{"type":"system","subtype":"turn_began_before_init"}"#]));
    let mut config = settings(&dir, child_script(&dir, &script), None);
    config.startup_timeout_ms = 1500.0;
    serve_with(&fake, config, &log, |serve| serve.release.startup_ms = 8000.0).await;
    let lines = log.lines();
    let began = at(&lines, "[runner:session] cse_hang a turn started (signal on the activity channel): until the child has initialized, --startup-timeout-min now counts from its last line on the activity channel");
    let releasing = at(&lines, "[runner:session] cse_hang no child output for 8s \u{2014} releasing");
    let parked = at(&lines, "[runner:session] cse_hang released after post-session hook \u{2014} parked server-side");
    assert!(began < releasing && releasing < parked, "{lines:#?}");
    assert_eq!(lines.iter().filter(|l| l.contains("idle clock armed")).count(), 1, "{lines:#?}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_startup_limit_of_zero_turns_the_startup_clock_off() {
    let dir = scratch("startup-off");
    let fake = fake_releasing("cse_off", "1", Vec::new()).await;
    let log = Log::quiet();
    serve_with(&fake, settings(&dir, child_script(&dir, "sleep 1\nexit 0"), None), &log, |serve| serve.release.startup_ms = 0.0).await;
    let lines = log.lines();
    at(&lines, "Session cse_off finished: completed");
    assert!(!lines.iter().any(|l| l.contains("idle clock armed") || l.contains("releasing")), "{lines:#?}");
    assert!(!released_path(&fake, "cse_off"));
    assert_eq!(deregister_body(&fake), json!({}));
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn an_idle_session_is_released_at_the_release_idle_session_limit() {
    let dir = scratch("idle-release");
    let fake = fake_releasing("cse_idle", "1", Vec::new()).await;
    let log = Log::quiet();
    let script = format!("{}\nsleep 30", tee(&[INIT, USER, RESULT]));
    serve_with(&fake, settings(&dir, child_script(&dir, &script), None), &log, |serve| serve.release.idle_ms = 1000.0).await;
    let lines = log.lines();
    let armed = at_shape(&lines, "[runner:session] cse_idle idle clock armed (turn-end): releases in 1s at ", " unless new activity arrives");
    let releasing = at(&lines, "[runner:session] cse_idle user idle 1s \u{2014} releasing");
    let parked = at(&lines, "[runner:session] cse_idle released after post-session hook \u{2014} parked server-side");
    assert!(armed < releasing && releasing < parked, "{lines:#?}");
    assert!(lines.contains(&"[runner:session] Result: subtype=success".to_string()), "{lines:#?}");
    assert_eq!(deregister_body(&fake), json!({"reason": "idle_release"}));
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_fresh_hold_file_keeps_an_idle_session_until_the_max_hold() {
    let dir = scratch("hold-cap");
    let hold = dir.join("hold");
    std::fs::write(&hold, "running").unwrap();
    let fake = fake_releasing("cse_hold", "1", Vec::new()).await;
    let log = Log::quiet();
    let script = format!("{}\nsleep 30", tee(&[INIT, RESULT]));
    let file = hold.to_string_lossy().into_owned();
    let held_file = file.clone();
    serve_with(&fake, settings(&dir, child_script(&dir, &script), None), &log, move |serve| {
        serve.release.idle_ms = 1000.0;
        serve.release.hold_file = Some(held_file);
        serve.release.max_hold_ms = 3000.0;
        serve.release.hold_recheck_ms = 1000.0;
    })
    .await;
    let lines = log.lines();
    let held = at_shape(&lines, &format!("[runner:session] cse_hold idle release held: {file} says a process the session left running still lives \u{2014} looking again every 1s, until "), " at most (--max-hold-min)");
    let capped = at(&lines, "[runner:session] cse_hold idle release no longer held: 3s have passed since the session went idle (--max-hold-min)");
    let releasing = at(&lines, "[runner:session] cse_hold user idle 1s \u{2014} releasing");
    assert!(held < capped && capped < releasing, "{lines:#?}");
    assert_eq!(lines.iter().filter(|l| l.contains("idle release held:")).count(), 1, "the hold is announced once");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_hold_file_that_goes_away_is_looked_at_once_more_then_releases() {
    let dir = scratch("hold-gone");
    let hold = dir.join("hold");
    std::fs::write(&hold, "running").unwrap();
    let fake = fake_releasing("cse_gone_hold", "1", Vec::new()).await;
    let log = Log::quiet();
    let script = format!("{}\nsleep 30", tee(&[INIT, RESULT]));
    let file = hold.to_string_lossy().into_owned();
    let held_file = file.clone();
    let watcher = {
        let (log, hold) = (log.clone(), hold.clone());
        tokio::spawn(async move {
            line_appears(&log, "[runner:session] cse_gone_hold idle release held: ").await;
            std::fs::remove_file(&hold).unwrap();
        })
    };
    serve_with(&fake, settings(&dir, child_script(&dir, &script), None), &log, move |serve| {
        serve.release.idle_ms = 1000.0;
        serve.release.hold_file = Some(held_file);
        serve.release.max_hold_ms = 60_000.0;
        serve.release.hold_recheck_ms = 1000.0;
    })
    .await;
    watcher.await.unwrap();
    let lines = log.lines();
    let gone = format!("{file} is gone, not a regular file, or has not changed in 3m");
    let again = at(&lines, &format!("[runner:session] cse_gone_hold idle release still held: {gone} \u{2014} looking once more before releasing"));
    let ended = at(&lines, &format!("[runner:session] cse_gone_hold idle release no longer held: {gone}"));
    let releasing = at(&lines, "[runner:session] cse_gone_hold user idle 1s \u{2014} releasing");
    assert!(again < ended && ended < releasing, "{lines:#?}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_reopened_session_ready_and_idle_is_released_at_the_idle_limit() {
    let dir = scratch("ready-idle");
    let fake = fake_releasing("cse_ready", "2", Vec::new()).await;
    let log = Log::quiet();
    let script = format!("{}\nsleep 30", tee(&[r#"{"type":"system","subtype":"ready_idle"}"#]));
    let health = Arc::new(super::super::health::Health::new("runner_1", "host", 1, None));
    let gauge = {
        let (log, health) = (log.clone(), health.clone());
        tokio::spawn(async move {
            line_appears(&log, "[runner:session] cse_ready child is ready and idle").await;
            health.metrics()
        })
    };
    let watched = health.clone();
    serve_with(&fake, settings(&dir, child_script(&dir, &script), None), &log, move |serve| {
        serve.release.idle_ms = 1000.0;
        serve.release.startup_ms = 600_000.0;
        serve.health = Some(watched);
    })
    .await;
    let lines = log.lines();
    let armed = at_shape(&lines, "[runner:session] cse_ready idle clock armed (ready and idle): releases in 1s at ", " unless new activity arrives");
    let ready = at_shape(&lines, "[runner:session] cse_ready child is ready and idle with nothing to run; --release-idle-session-min applies: releases at ", " unless input arrives");
    let releasing = at(&lines, "[runner:session] cse_ready ready and idle with nothing to run, no input for 1s \u{2014} releasing");
    assert!(armed < ready && ready < releasing, "{lines:#?}");
    assert!(gauge.await.unwrap().contains("\nclaude_code_self_hosted_runner_ready_idle_sessions 1\n"));
    assert!(health.metrics().contains("\nclaude_code_self_hosted_runner_ready_idle_sessions 0\n"));
    assert_eq!(deregister_body(&fake), json!({"reason": "idle_release"}));
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_first_worker_ready_and_idle_keeps_its_startup_limit() {
    let dir = scratch("ready-first");
    let fake = fake_releasing("cse_first", "1", Vec::new()).await;
    let log = Log::quiet();
    let script = format!("{}\nsleep 30", tee(&[r#"{"type":"system","subtype":"ready_idle"}"#]));
    serve_with(&fake, settings(&dir, child_script(&dir, &script), None), &log, |serve| {
        serve.release.idle_ms = 1000.0;
        serve.release.startup_ms = 8000.0;
    })
    .await;
    let lines = log.lines();
    let ready = at_shape(&lines, "[runner:session] cse_first child is ready and idle with nothing to run; --startup-timeout-min still applies: releases at ", " unless input arrives");
    let releasing = at(&lines, "[runner:session] cse_first ready and idle with nothing to run, no input for 8s \u{2014} releasing");
    assert!(ready < releasing, "{lines:#?}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_session_parked_at_a_prompt_is_released_at_once_and_rearmed_when_declined() {
    let dir = scratch("awaiting");
    let fake = fake_releasing("cse_parked", "1", vec![false]).await;
    let log = Log::quiet();
    let script = format!("{}\nsleep 30", tee(&[INIT, USER, r#"{"type":"system","subtype":"session_state_changed","state":"requires_action","waiting_on_user":true}"#]));
    serve_with(&fake, settings(&dir, child_script(&dir, &script), None), &log, |serve| serve.release.idle_ms = 1000.0).await;
    let lines = log.lines();
    let armed = at_shape(&lines, "[runner:session] cse_parked idle clock armed (awaiting-action): releases in 1s at ", " unless new activity arrives");
    let first = at(&lines, "[runner:session] cse_parked awaiting user action 1s \u{2014} releasing");
    let declined = at(&lines, "[runner:session] cse_parked released=false while parked at prompt (queued event behind prompt) \u{2014} keeping session, re-arming");
    let released = at(&lines, "[runner:session] cse_parked released \u{2014} aborting child");
    assert!(armed < first && first < declined && declined < released, "{lines:#?}");
    assert_eq!(lines.iter().filter(|l| *l == "[runner:session] cse_parked awaiting user action 1s \u{2014} releasing").count(), 2);
    assert!(!lines.iter().any(|l| l.contains("released after post-session hook")), "a parked session's release is not ordered after its end");
    assert_eq!(deregister_body(&fake), json!({"reason": "idle_release"}));
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn at_the_max_session_age_a_session_parked_at_a_connector_prompt_mid_tool_is_released_as_paused() {
    let dir = scratch("max-age-parked");
    let fake = fake_releasing("cse_ask", "1", Vec::new()).await;
    let log = Log::quiet();
    let tool = r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"toolu_1","name":"mcp__crm__update","input":{}}]}}"#;
    let parked = r#"{"type":"system","subtype":"session_state_changed","state":"requires_action","waiting_on_user":true}"#;
    let script = format!("{}\nsleep 30", tee(&[INIT, USER, tool, parked]));
    let mut config = settings(&dir, child_script(&dir, &script), None);
    config.max_lifetime_ms = 8000.0;
    config.max_lifetime_grace_ms = 60_000.0;
    serve_against(&fake, config, &log).await;
    let lines = log.lines();
    let idle = at(&lines, "[runner:session] cse_ask max session age reached while idle \u{2014} releasing now");
    let handed = at(&lines, "[runner:session] cse_ask max session age reached (8000ms) while not mid-turn \u{2014} handing to the poll loop's release instead of terminating (hard stop in 60000ms if it is still alive)");
    let released = at(&lines, "[runner:session] cse_ask released \u{2014} aborting child");
    assert!(idle < handed && idle < released, "{lines:#?}");
    assert!(released_path(&fake, "cse_ask"), "{:?}", fake.paths());
    assert!(!lines.iter().any(|l| l.contains("terminating (hard stop)") || l.starts_with("[runner:stuck]")), "{lines:#?}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn at_the_max_session_age_an_idle_session_is_released_not_killed() {
    let dir = scratch("max-age-idle");
    let fake = fake_releasing("cse_old", "1", Vec::new()).await;
    let log = Log::quiet();
    let script = format!("{}\nsleep 30", tee(&[INIT, USER, RESULT]));
    let mut config = settings(&dir, child_script(&dir, &script), None);
    config.max_lifetime_ms = 8000.0;
    config.max_lifetime_grace_ms = 60_000.0;
    serve_against(&fake, config, &log).await;
    let lines = log.lines();
    let reached = at(&lines, "[runner:session] cse_old max session age reached (8000ms) while not mid-turn \u{2014} handing to the poll loop's release instead of terminating (hard stop in 60000ms if it is still alive)");
    let idle = at(&lines, "[runner:session] cse_old max session age reached while idle \u{2014} releasing now");
    let releasing = at(&lines, "[runner:session] cse_old max session age reached \u{2014} releasing");
    let parked = at(&lines, "[runner:session] cse_old released after post-session hook \u{2014} parked server-side");
    assert!(idle < reached && idle < releasing && releasing < parked, "{lines:#?}");
    assert!(!lines.iter().any(|l| l.starts_with("[runner:stuck]")), "{lines:#?}");
    assert!(!fake.paths().iter().any(|p| p.contains("report-failure")));
    assert_eq!(deregister_body(&fake), json!({}));
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn at_the_max_session_age_a_turn_that_never_ends_is_stopped_at_the_hard_stop() {
    let dir = scratch("max-age-busy");
    let fake = fake_releasing("cse_busy", "1", Vec::new()).await;
    let log = Log::quiet();
    let script = format!("{}\nsleep 30", tee(&[INIT, ASSISTANT]));
    let mut config = settings(&dir, child_script(&dir, &script), None);
    config.max_lifetime_ms = 8000.0;
    config.max_lifetime_grace_ms = 1000.0;
    serve_against(&fake, config, &log).await;
    let lines = log.lines();
    let waiting = at(&lines, "[runner:session] cse_busy max session age reached (8000ms) \u{2014} waiting up to 1000ms for the in-flight turn to park or finish (it is then released; terminated at the hard stop otherwise)");
    let mid = at(&lines, "[runner:session] cse_busy max session age reached mid-turn \u{2014} releasing as soon as the current turn finishes");
    let hard = at_shape(&lines, "[runner:session] cse_busy still mid-turn, or its release was not accepted, within 1000ms of the max session age (8000ms) \u{2014} terminating (hard stop) pid=", "");
    let exited = at_shape(&lines, "[runner:session] cse_busy child exited pid=", "(interrupted \u{2014} we asked)");
    assert!(mid < waiting && waiting < hard && hard < exited, "{lines:#?}");
    assert!(!released_path(&fake, "cse_busy"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn at_the_retire_time_a_session_mid_turn_is_released_when_its_turn_ends() {
    let dir = scratch("retire-mid-turn");
    let fake = fake_releasing("cse_turn", "1", Vec::new()).await;
    let log = Log::quiet();
    let script = format!("{}\nsleep 10\n{}\nsleep 30", tee(&[INIT, ASSISTANT]), tee(&[RESULT]));
    serve_retiring(&fake, settings(&dir, child_script(&dir, &script), None), &log, now_ms() + 8000.0).await;
    let lines = log.lines();
    let mid = at(&lines, "[runner:session] cse_turn retire time passed mid-turn \u{2014} releasing as soon as the current turn finishes");
    let releasing = at(&lines, "[runner:session] cse_turn retire time passed \u{2014} releasing");
    let parked = at(&lines, "[runner:session] cse_turn released after post-session hook \u{2014} parked server-side");
    let exit = at(&lines, "[runner:exit] retire time passed and no active sessions \u{2014} exiting before the host kills this runner.");
    assert!(mid < releasing && releasing < parked && parked < exit, "{lines:#?}");
    assert_eq!(deregister_body(&fake), json!({"reason": "retire_at"}));
    let _ = std::fs::remove_dir_all(&dir);
}

fn signal_after(log: &Log, head: &'static str) -> tokio::sync::mpsc::UnboundedReceiver<&'static str> {
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    let log = log.clone();
    tokio::spawn(async move {
        line_appears(&log, head).await;
        let _ = tx.send("SIGTERM");
    });
    rx
}

const ASSISTANT: &str = r#"{"type":"assistant","message":{"content":[]}}"#;
const ASSISTANT_SEEN: &str = "[runner:session] Activity: assistant message";
const RESULT_SEEN: &str = "[runner:session] Result: subtype=success";

#[tokio::test]
async fn a_deferred_shutdown_keeps_serving_until_the_idle_clock_releases_the_session() {
    let dir = scratch("defer-idle");
    let fake = fake_releasing("cse_defer", "1", Vec::new()).await;
    let log = Log::quiet();
    let script = format!("{}\nsleep 2\n{}\nsleep 30", tee(&[INIT, ASSISTANT]), tee(&[RESULT]));
    let signals = signal_after(&log, ASSISTANT_SEEN);
    serve_with(&fake, settings(&dir, child_script(&dir, &script), None), &log, move |serve| {
        serve.release.idle_ms = 1000.0;
        serve.defer_ms = 60_000.0;
        serve.defer_line = Some("[runner] --defer-shutdown-max-min is set (1m): \u{2026}".into());
        serve.test_signals = Some(signals);
    })
    .await;
    let lines = log.lines();
    let deferring = at_shape(&lines, "Received shutdown signal, deferring drain: refusing new work, serving the attached sessions until they are released or 1m passes; a second signal drains immediately (SIGTERM; uptime ", "; 1 active session(s), 0 of them idle)");
    let repeated = at(&lines, "[runner] --defer-shutdown-max-min is set (1m): \u{2026}");
    let requested = at(&lines, "[runner:shutdown] shutdown requested \u{2014} deferring drain: 1 active session(s), refusing new work; each is released once its user has been idle 1s (--release-idle-session-min) or when it ends; 1m after the signal every session still attached is released at once; exiting as soon as the slots are empty");
    let releasing = at(&lines, "[runner:session] cse_defer user idle 1s \u{2014} releasing");
    let parked = at(&lines, "[runner:session] cse_defer released after post-session hook \u{2014} parked server-side");
    let exit = at(&lines, "[runner:exit] shutdown requested and every attached session has been released \u{2014} exiting.");
    assert!(deferring < repeated && repeated < requested && requested < releasing && releasing < parked && parked < exit, "{lines:#?}");
    assert!(!lines.iter().any(|l| l.starts_with("Received shutdown signal, draining")), "{lines:#?}");
    assert_eq!(deregister_body(&fake), json!({"reason": "shutdown_signal"}));
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn at_the_defer_ceiling_an_idle_session_is_released() {
    let dir = scratch("defer-ceiling");
    let fake = fake_releasing("cse_ceiling", "1", Vec::new()).await;
    let log = Log::quiet();
    let script = format!("{}\nsleep 30", tee(&[INIT, USER, RESULT]));
    let signals = signal_after(&log, RESULT_SEEN);
    serve_with(&fake, settings(&dir, child_script(&dir, &script), None), &log, move |serve| {
        serve.defer_ms = 1000.0;
        serve.ceiling_grace_ms_override = Some(15_000.0);
        serve.idle_explicit = true;
        serve.test_signals = Some(signals);
    })
    .await;
    let lines = log.lines();
    let requested = at(&lines, "[runner:shutdown] shutdown requested \u{2014} deferring drain: 1 active session(s), refusing new work; none is released early (--release-idle-session-min is 0 or unusable); 1s after the signal every session still attached is released at once; exiting as soon as the slots are empty");
    let ceiling = at(&lines, "[runner:shutdown] defer ceiling reached (1s) \u{2014} releasing the remaining 1 session(s) now; any still attached after 30s will be drained");
    let idle = at(&lines, "[runner:session] cse_ceiling defer ceiling passed while idle \u{2014} releasing now");
    let releasing = at(&lines, "[runner:session] cse_ceiling defer ceiling passed \u{2014} releasing");
    let exit = at(&lines, "[runner:exit] shutdown requested and every attached session has been released \u{2014} exiting.");
    assert!(requested < ceiling && ceiling < idle && idle < releasing && releasing < exit, "{lines:#?}");
    assert!(!lines.iter().any(|l| l.contains("still attached after the post-ceiling grace")), "{lines:#?}");
    assert!(released_path(&fake, "cse_ceiling"));
    assert_eq!(deregister_body(&fake), json!({"reason": "shutdown_signal"}));
    let _ = std::fs::remove_dir_all(&dir);
}

fn gate(name: &str) -> String {
    format!("while [ ! -f \"$out/{name}\" ]; do sleep 0.02; done")
}

fn open_gate_after(log: &Log, head: &'static str, dir: &Path, name: &'static str) {
    let (log, path) = (log.clone(), dir.join(name));
    tokio::spawn(async move {
        line_appears(&log, head).await;
        std::fs::write(path, "").unwrap();
    });
}

const STATE_IDLE: &str = r#"{"type":"system","subtype":"session_state_changed","state":"idle"}"#;

#[tokio::test]
async fn an_asked_for_release_waits_until_the_finished_turn_has_been_reported() {
    let dir = scratch("settle");
    let fake = fake_releasing("cse_settle", "1", Vec::new()).await;
    let log = Log::quiet();
    let script = format!("{}\n{}\n{}\n{}\n{}\nsleep 30", tee(&[INIT, ASSISTANT]), gate("turn-ends"), tee(&[RESULT]), gate("reported"), tee(&[STATE_IDLE]));
    let signals = signal_after(&log, ASSISTANT_SEEN);
    open_gate_after(&log, "[runner:session] cse_settle defer ceiling passed mid-turn", &dir, "turn-ends");
    open_gate_after(&log, "[runner:session] cse_settle defer ceiling passed \u{2014} release held until", &dir, "reported");
    let mut config = settings(&dir, child_script(&dir, &script), None);
    config.post_turn_settle_ms = 600_000.0;
    serve_with(&fake, config, &log, move |serve| {
        serve.defer_ms = 500.0;
        serve.ceiling_grace_ms_override = Some(15_000.0);
        serve.idle_explicit = true;
        serve.test_signals = Some(signals);
    })
    .await;
    let lines = log.lines();
    let mid = at(&lines, "[runner:session] cse_settle defer ceiling passed mid-turn \u{2014} releasing as soon as the current turn finishes");
    let held = at(&lines, "[runner:session] cse_settle defer ceiling passed \u{2014} release held until the finished turn has been reported to the server (at most SELF_HOSTED_RUNNER_POST_TURN_SETTLE_MS, default 7s)");
    let releasing = at(&lines, "[runner:session] cse_settle defer ceiling passed \u{2014} releasing");
    let parked = at(&lines, "[runner:session] cse_settle released after post-session hook \u{2014} parked server-side");
    assert!(mid < held && held < releasing && releasing < parked, "{lines:#?}");
    assert_eq!(lines.iter().filter(|l| l.contains("release held until")).count(), 1, "{lines:#?}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn the_turn_state_a_poll_gives_is_logged_when_it_changes_and_shown_on_metrics() {
    let dir = scratch("turn-state");
    let base_cell: Arc<Mutex<String>> = Arc::default();
    let cell = base_cell.clone();
    let fake = Fake::start(Box::new(move |method, path, body, earlier| {
        if path == "/v1/code/runners/self-hosted/runners/runner_1/poll" {
            let state = if earlier < 3 { "SESSION_TURN_STATE_BUSY" } else { "SESSION_TURN_STATE_REST" };
            return (
                200,
                json!({"assignment_ids": ["cse_turns"], "lease_expires_at": lease(), "session_assignments": [{"session_id": "cse_turns", "client_platform": "web", "turn_signal": {"state": state, "worker_epoch": 2, "act": earlier >= 3}}]}),
            );
        }
        let base = cell.lock().unwrap().clone();
        one_session("cse_turns", remote_for(&base))(method, path, body, earlier)
    }))
    .await;
    *base_cell.lock().unwrap() = fake.base.clone();
    let log = Log::quiet();
    let health = Arc::new(crate::runner::health::Health::new("runner_1", "host", 1, None));
    let script = format!("{}\nsleep 30", tee(&[INIT, ASSISTANT]));
    let (tx, signals) = tokio::sync::mpsc::unbounded_channel();
    let metrics: Arc<Mutex<String>> = Arc::default();
    {
        let (log, health, metrics) = (log.clone(), health.clone(), metrics.clone());
        tokio::spawn(async move {
            line_appears(&log, "[runner:session] cse_turns turn state from the server: rest").await;
            *metrics.lock().unwrap() = health.metrics();
            let _ = tx.send("SIGTERM");
        });
    }
    let mut config = settings(&dir, child_script(&dir, &script), None);
    config.health = Some(health.clone());
    serve_with(&fake, config, &log, move |serve| {
        serve.health = Some(health);
        serve.test_signals = Some(signals);
    })
    .await;
    let lines = log.lines();
    let busy = at(&lines, "[runner:session] cse_turns turn state from the server: busy (worker epoch 2, report only)");
    let rest = at(&lines, "[runner:session] cse_turns turn state from the server: rest (worker epoch 2, acting on it)");
    assert!(busy < rest, "{lines:#?}");
    assert_eq!(lines.iter().filter(|l| l.contains("turn state from the server: busy")).count(), 1, "a state is logged once, not on every poll: {lines:#?}");
    let shown = metrics.lock().unwrap().clone();
    assert!(shown.lines().any(|l| l == "claude_code_self_hosted_runner_session_turn_state{session_id=\"session_turns\",client_platform=\"web\",state=\"rest\"} 1"), "{shown}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_session_still_attached_after_the_post_ceiling_grace_is_drained() {
    let dir = scratch("defer-drain");
    let fake = fake_releasing("cse_stuck", "1", Vec::new()).await;
    let log = Log::quiet();
    let script = format!("{}\ntrap 'exit 143' TERM\nsleep 30 &\nwait", tee(&[INIT, ASSISTANT]));
    let signals = signal_after(&log, ASSISTANT_SEEN);
    serve_with(&fake, settings(&dir, child_script(&dir, &script), None), &log, move |serve| {
        serve.defer_ms = 1000.0;
        serve.ceiling_grace_ms_override = Some(300.0);
        serve.test_signals = Some(signals);
    })
    .await;
    let lines = log.lines();
    let mid = at(&lines, "[runner:session] cse_stuck defer ceiling passed mid-turn \u{2014} releasing as soon as the current turn finishes");
    let attached = at(&lines, "[runner:shutdown] 1 session(s) still attached after the post-ceiling grace \u{2014} falling back to a drain");
    let drain = at_shape(&lines, "[runner:shutdown] post-ceiling grace expired with sessions still attached \u{2014} draining active sessions... (no new signal; uptime ", "; 1 active session(s), 0 of them idle)");
    let draining = at(&lines, "Draining 1 active session(s)...");
    assert!(mid < attached && attached < drain && drain < draining, "{lines:#?}");
    assert!(!released_path(&fake, "cse_stuck"));
    assert_eq!(deregister_body(&fake), json!({"reason": "shutdown_signal"}));
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_drain_waits_for_the_turn_in_flight_and_reports_the_hold() {
    let dir = scratch("drain-wait");
    let fake = fake_releasing("cse_wait", "1", Vec::new()).await;
    let log = Log::quiet();
    let script = format!("{}\n{}\n{}\nsleep 30", tee(&[INIT, ASSISTANT]), gate("turn-ends"), tee(&[RESULT, STATE_IDLE]));
    let signals = signal_after(&log, ASSISTANT_SEEN);
    open_gate_after(&log, "[runner] drain-wait: 1 turn(s) in flight", &dir, "turn-ends");
    let mut config = settings(&dir, child_script(&dir, &script), None);
    config.post_turn_settle_ms = 600_000.0;
    serve_with(&fake, config, &log, move |serve| {
        serve.drain_wait_ms = 50_000.0;
        serve.test_signals = Some(signals);
    })
    .await;
    let lines = log.lines();
    let draining = at_shape(&lines, "Received shutdown signal, draining active sessions... (SIGTERM; uptime ", "; 1 active session(s), 0 of them idle)");
    let waiting = at(&lines, "[runner] drain-wait: 1 turn(s) in flight, 0 background task(s) live across 1 session(s) \u{2014} waiting up to 50s before stopping session(s)");
    let finished = at(&lines, "[runner] drain-wait: in-flight work finished \u{2014} stopping session(s)");
    let stopping = at(&lines, "Draining 1 active session(s)...");
    assert!(draining < waiting && waiting < finished && finished < stopping, "{lines:#?}");
    let body = deregister_body(&fake);
    assert_eq!(body["reason"], "shutdown_signal");
    assert_eq!(body["drain_hold"]["outcome"], "RUNNER_DRAIN_HOLD_OUTCOME_FINISHED");
    assert_eq!(body["drain_hold"]["cap_ms"], 50_000);
    assert_eq!(body["drain_hold"]["busy_session_ids_at_release"], json!([]));
    assert!(body["drain_hold"]["held_ms"].as_i64().unwrap() >= 2000, "{body}");
    let _ = std::fs::remove_dir_all(&dir);
}

async fn start_dir_session(name: &str, id: &'static str, start_dir: &str, server_cwd: Option<&'static str>) -> (PathBuf, Fake, Log) {
    use std::os::unix::fs::PermissionsExt;
    let dir = scratch(name);
    let hooks = dir.join("hooks");
    std::fs::create_dir_all(&hooks).unwrap();
    std::fs::write(hooks.join("checkout"), "#!/bin/sh\nmkdir -p \"$CLAUDE_RUNNER_CHECKOUT_PATH/.git\" \"$CLAUDE_RUNNER_CHECKOUT_PATH/services/api\" \"$CLAUDE_RUNNER_CHECKOUT_PATH/vendor/lib/.git\"\n").unwrap();
    std::fs::set_permissions(hooks.join("checkout"), std::fs::Permissions::from_mode(0o755)).unwrap();
    let base_cell: Arc<Mutex<String>> = Arc::default();
    let cell = base_cell.clone();
    let fake = Fake::start(Box::new(move |method, path, body, earlier| {
        let base = cell.lock().unwrap().clone();
        let mut remote = remote_for(&base);
        remote["sources"] = json!([{"type": "git_repository", "url": "https://github.com/acme/web"}]);
        if let Some(cwd) = server_cwd {
            remote["cwd"] = json!(cwd);
        }
        one_session(id, remote)(method, path, body, earlier)
    }))
    .await;
    *base_cell.lock().unwrap() = fake.base.clone();
    let log = Log::quiet();
    let mut config = settings(&dir, child_script(&dir, "exit 0"), Some(hooks.to_string_lossy().into_owned()));
    config.start_dirs = vec![("acme/web".into(), start_dir.into())];
    serve_against(&fake, config, &log).await;
    (dir, fake, log)
}

fn start_folder_env(dir: &Path) -> Option<String> {
    std::fs::read_to_string(dir.join("env")).unwrap().lines().find_map(|line| line.strip_prefix("CLAUDE_RUNNER_START_FOLDER=").map(str::to_string))
}

#[tokio::test]
async fn a_start_folder_in_the_first_repository_reaches_the_child_as_its_real_path() {
    let (dir, _fake, log) = start_dir_session("start-dir-ok", "cse_sd_ok", "./services//api", None).await;
    let folder = start_folder_env(&dir).expect("the child gets the start folder");
    assert!(folder.ends_with("/services/api"), "{folder}");
    assert_eq!(crate::platform::canonicalize(&folder).unwrap(), PathBuf::from(&folder));
    assert!(log.lines().iter().any(|l| l == "[runner:session] cse_sd_ok: start folder \"./services//api\" of acme/web passed to Claude Code"), "{:#?}", log.lines());
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_refused_start_folder_is_logged_and_told_to_the_session() {
    let (dir, fake, log) = start_dir_session("start-dir-refused", "cse_sd_no", "vendor/lib", None).await;
    assert_eq!(start_folder_env(&dir), None);
    let because = "it is, or lies in, another repository inside acme/web";
    let lines = log.lines();
    assert!(lines.iter().any(|l| l.starts_with(&format!("[runner:warn] cse_sd_no: start folder \"vendor/lib\" refused: {because}. The session starts in "))), "{lines:#?}");
    let posted = fake.seen().into_iter().find(|s| s.path == "/v1/code/sessions/cse_sd_no/worker/events").expect("the notice is posted");
    assert_eq!(posted.body["worker_epoch"], 1);
    let notice = &posted.body["events"][0]["payload"];
    assert_eq!(notice["type"], "system");
    assert_eq!(notice["subtype"], "informational");
    assert_eq!(notice["level"], "warning");
    assert_eq!(notice["session_id"], "cse_sd_no");
    assert_eq!(
        notice["content"],
        format!("The start folder that this runner's operator set (\"vendor/lib\") was not used: {because}. Claude started where it would without one. For the runner's operator: choose a folder that is not in a submodule or another git repository. If a session left a .git there in the runner's clone, remove it.")
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_start_folder_is_not_applied_where_the_server_chose_the_folder() {
    let (dir, fake, log) = start_dir_session("start-dir-server", "cse_sd_cwd", "services/api", Some("work")).await;
    assert_eq!(start_folder_env(&dir), None);
    assert!(
        log.lines().iter().any(|l| l == "[runner:session] cse_sd_cwd: start folder \"services/api\" not applied: the server chose where this session starts"),
        "{:#?}",
        log.lines()
    );
    assert!(!fake.paths().iter().any(|p| p.ends_with("/worker/events")));
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn each_repository_a_checkout_hook_prepares_gets_its_own_folder() {
    use std::os::unix::fs::PermissionsExt;
    let dir = scratch("checkout-names");
    let hooks = dir.join("hooks");
    std::fs::create_dir_all(&hooks).unwrap();
    std::fs::write(hooks.join("checkout"), format!("#!/bin/sh\nmkdir -p \"$CLAUDE_RUNNER_CHECKOUT_PATH/.git\"\necho \"$CLAUDE_RUNNER_CHECKOUT_PATH\" >> \"{}/checkouts\"\n", dir.display())).unwrap();
    std::fs::set_permissions(hooks.join("checkout"), std::fs::Permissions::from_mode(0o755)).unwrap();
    let base_cell: Arc<Mutex<String>> = Arc::default();
    let cell = base_cell.clone();
    let fake = Fake::start(Box::new(move |method, path, body, earlier| {
        let base = cell.lock().unwrap().clone();
        let mut remote = remote_for(&base);
        remote["sources"] = json!([
            {"type": "git_repository", "url": "https://github.com/acme/web"},
            {"type": "git_repository", "url": "https://github.com/Acme/Web"},
        ]);
        one_session("cse_names", remote)(method, path, body, earlier)
    }))
    .await;
    *base_cell.lock().unwrap() = fake.base.clone();
    let log = Log::quiet();
    serve_with(&fake, settings(&dir, child_script(&dir, "exit 0"), Some(hooks.to_string_lossy().into_owned())), &log, |s| {
        s.poll_interval_override_ms = Some(10_000);
    })
    .await;
    let checkouts = std::fs::read_to_string(dir.join("checkouts")).unwrap();
    let names: Vec<&str> = checkouts.lines().map(|line| line.rsplit('/').next().unwrap()).collect();
    assert_eq!(names, ["acme-web", "Acme-Web-2"], "{checkouts}");
    assert!(
        log.lines().iter().any(|l| l == "[runner:hook] the folder name Acme-Web is already used in this session (ignoring case); Acme/Web goes in Acme-Web-2"),
        "{:#?}",
        log.lines()
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn the_delivered_mcp_servers_reach_the_child_with_the_runners_copy() {
    use base64::Engine;
    let dir = scratch("mcp-delivered");
    let servers = r#"{"mcpServers":{"linear":{"type":"http","url":"https://mcp.linear.app/mcp"}}}"#;
    let content = base64::engine::general_purpose::STANDARD.encode(servers);
    let base_cell: Arc<Mutex<String>> = Arc::default();
    let cell = base_cell.clone();
    let fake = Fake::start(Box::new(move |method, path, body, earlier| {
        let mut remote = remote_for(&cell.lock().unwrap());
        remote["mcp_config"] = json!({"content": content});
        one_session("cse_mcp", remote)(method, path, body, earlier)
    }))
    .await;
    *base_cell.lock().unwrap() = fake.base.clone();
    let log = Log::quiet();
    let body = "cp \"$CLAUDE_CODE_REMOTE_MCP_CONFIG\" \"$out/copy\"\nprev=\nfor a in \"$@\"; do [ \"$prev\" = --mcp-config ] && cp \"$a\" \"$out/delivered\"; prev=\"$a\"; done\nexit 0";
    serve_against(&fake, settings(&dir, child_script(&dir, body), None), &log).await;
    let config_dir = dir.join("_sessions").join("cse_mcp.claude-config");
    let args: Vec<String> = std::fs::read_to_string(dir.join("args")).unwrap().lines().map(str::to_string).collect();
    let at = args.iter().position(|a| a == "--mcp-config").expect("--mcp-config is passed");
    assert_eq!(args[at - 1], config_dir.join("claude-code-debug.txt").to_string_lossy());
    assert_eq!(args[at + 1], config_dir.join("mcp-config.json").to_string_lossy());
    assert_eq!(std::fs::read_to_string(dir.join("delivered")).unwrap(), servers);
    assert_eq!(std::fs::read_to_string(dir.join("copy")).unwrap(), servers);
    assert!(!config_dir.join("mcp-config.json").exists() && !config_dir.join("mcp-config.delivered.json").exists());
    assert!(log.lines().iter().any(|l| *l == format!("[runner:session] Wrote MCP config to {} ({} bytes)", config_dir.join("mcp-config.json").display(), servers.len())));
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_runner_with_capacity_two_runs_two_sessions_side_by_side() {
    let dir = scratch("capacity-two");
    let base_cell: Arc<Mutex<String>> = Arc::default();
    let cell = base_cell.clone();
    let polled_again = dir.join("polled-again");
    let fake = Fake::start(Box::new(move |method, path, body, earlier| {
        let base = cell.lock().unwrap().clone();
        if path == "/v1/code/runners/self-hosted/runners/runner_1/poll" {
            if earlier == 0 {
                return (200, json!({"assignment_ids": ["cse_a", "cse_b"], "lease_expires_at": lease()}));
            }
            std::fs::write(&polled_again, "").unwrap();
            return (200, json!({"assignment_ids": ["cse_b"], "lease_expires_at": lease()}));
        }
        let id = if path.contains("cse_a") { "cse_a" } else { "cse_b" };
        one_session(id, remote_for(&base))(method, path, body, earlier)
    }))
    .await;
    *base_cell.lock().unwrap() = fake.base.clone();
    let body = "id=\"$CLAUDE_CODE_REMOTE_SESSION_ID\"\ntouch \"$out/started-$id\"\ni=0\nuntil [ -e \"$out/started-cse_a\" ] && [ -e \"$out/started-cse_b\" ]; do i=$((i+1)); [ $i -gt 400 ] && exit 1; sleep 0.05; done\n[ \"$id\" = cse_a ] && exit 0\ni=0\nuntil [ -e \"$out/polled-again\" ]; do i=$((i+1)); [ $i -gt 400 ] && exit 1; sleep 0.05; done\nexit 0";
    let mut config = settings(&dir, child_script(&dir, body), None);
    config.capacity = 2;
    let log = Log::quiet();
    serve_with(&fake, config, &log, |s| s.poll_interval_override_ms = Some(20_000)).await;
    let lines = log.lines();
    let first = at(&lines, "Picked up session cse_a (1/2 active)");
    let second = at(&lines, "Picked up session cse_b (2/2 active)");
    let a_done = at(&lines, "Session cse_a finished: completed");
    let b_done = at(&lines, "Session cse_b finished: completed");
    assert!(first < second && second < a_done && a_done < b_done, "{lines:#?}");
    let polls: Vec<Value> = fake.seen().into_iter().filter(|s| s.path.ends_with("/poll")).map(|s| s.body["available_capacity"].clone()).collect();
    assert_eq!(polls[..2], [json!(2), json!(1)], "{polls:?}");
    assert!(!fake.paths().iter().any(|p| p.contains("report-failure")), "{lines:#?}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_checkout_hook_past_its_time_limit_is_stopped_and_fails_the_setup() {
    use std::os::unix::fs::PermissionsExt;
    let hooked = |dir: &Path, script: &str| {
        let hooks = dir.join("hooks");
        std::fs::create_dir_all(&hooks).unwrap();
        std::fs::write(hooks.join("checkout"), script).unwrap();
        std::fs::set_permissions(hooks.join("checkout"), std::fs::Permissions::from_mode(0o755)).unwrap();
        hooks.to_string_lossy().into_owned()
    };
    let fake_for = |id: &'static str| async move {
        let base_cell: Arc<Mutex<String>> = Arc::default();
        let cell = base_cell.clone();
        let fake = Fake::start(Box::new(move |method, path, body, earlier| {
            let mut remote = remote_for(&cell.lock().unwrap());
            remote["sources"] = json!([{"type": "git_repository", "url": "https://github.com/acme/web"}]);
            one_session(id, remote)(method, path, body, earlier)
        }))
        .await;
        *base_cell.lock().unwrap() = fake.base.clone();
        fake
    };

    let dir = scratch("hook-timeout");
    let fake = fake_for("cse_slowhook").await;
    let hooks = hooked(&dir, "#!/bin/sh\n[ \"$1\" = --warm ] && exit 0\necho 'still cloning' >&2\nexec sleep 30\n");
    let _ = std::process::Command::new(dir.join("hooks/checkout")).arg("--warm").status();
    let mut config = settings(&dir, child_script(&dir, "exit 0"), Some(hooks));
    config.checkout_hook_timeout_ms = 10_000.0;
    let log = Log::quiet();
    serve_with(&fake, config, &log, |s| s.poll_interval_override_ms = Some(30_000)).await;
    for _ in 0..100 {
        if fake.paths().iter().any(|p| p.ends_with("/report-failure")) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(!dir.join("args").exists(), "the child must not start");
    let lines = log.lines();
    let timed_out = at(&lines, "[runner:hook:checkout] timed out after 10s (--checkout-hook-timeout-min) \u{2014} stopping the hook and failing this session's setup");
    let output = at(&lines, "[runner:hook:checkout] the hook's last output before the time limit: still cloning");
    assert!(timed_out < output, "{lines:#?}");
    let report = fake.seen().into_iter().find(|s| s.path.ends_with("/report-failure")).expect("reported");
    assert_eq!(report.body["setup_failure_kind"], "SETUP_FAILURE_KIND_CHECKOUT_HOOK_TIMEOUT");
    assert!(report.body["reason"].as_str().unwrap().contains("checkout hook timed out after 10s (the runner's --checkout-hook-timeout-min limit)"), "{:?}", report.body);
    let _ = std::fs::remove_dir_all(&dir);

    let dir = scratch("hook-no-limit");
    let fake = fake_for("cse_nolimit").await;
    let hooks = hooked(&dir, "#!/bin/sh\nsleep 0.5\nmkdir -p \"$CLAUDE_RUNNER_CHECKOUT_PATH/.git\"\n");
    let mut config = settings(&dir, child_script(&dir, "exit 0"), Some(hooks));
    config.checkout_hook_timeout_ms = 0.0;
    let log = Log::quiet();
    serve_with(&fake, config, &log, |s| s.poll_interval_override_ms = Some(10_000)).await;
    let lines = log.lines();
    assert!(lines.iter().any(|l| l == "Session cse_nolimit finished: completed"), "{lines:#?}");
    assert!(dir.join("args").exists(), "the child starts once the hook is done");
    assert!(!lines.iter().any(|l| l.contains("timed out after")), "{lines:#?}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn managed_hook_warnings_are_anonymous_and_once_per_failure_and_decision() {
    let dir = scratch("managed-failure");
    let fake = fake_with_session("cse_hooks").await;
    let log = Log::quiet();
    let missed = r#"{"type":"system","subtype":"hook_no_verdict","tier":"managed","reason":"could_not_start","callRefused":false,"hook_name":"private-hook"}"#;
    let refused = missed.replace("false", "true");
    let body = tee(&[INIT, missed, missed, &refused, RESULT]);
    serve_with(&fake, settings(&dir, child_script(&dir, &body), None), &log, |s| s.poll_interval_override_ms = Some(10_000)).await;
    let lines = log.lines();
    let warnings: Vec<_> = lines.iter().filter(|line| line.contains("PreToolUse hooks failed")).collect();
    assert_eq!(warnings.len(), 2);
    assert!(warnings[0].contains("usual permission check decided"));
    assert!(warnings[1].contains("call was refused"));
    assert!(warnings.iter().all(|line| !line.contains("private-hook")));
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn metrics_count_session_start_hook_errors_and_time_an_idle_session() {
    let dir = scratch("metrics-idle");
    let fake = fake_with_session("cse_idle").await;
    let log = Log::quiet();
    let health = Arc::new(crate::runner::health::Health::new("runner_1", "host", 1, None));
    let hook_error = r#"{"type":"system","subtype":"hook_response","hook_event":"SessionStart","outcome":"error"}"#;
    let script = format!("{}\nsleep 30", tee(&[INIT, hook_error, USER, RESULT]));
    let (tx, signals) = tokio::sync::mpsc::unbounded_channel();
    let metrics: Arc<Mutex<String>> = Arc::default();
    {
        let (log, health, metrics) = (log.clone(), health.clone(), metrics.clone());
        tokio::spawn(async move {
            line_appears(&log, RESULT_SEEN).await;
            tokio::time::sleep(Duration::from_millis(1100)).await;
            *metrics.lock().unwrap() = health.metrics();
            let _ = tx.send("SIGTERM");
        });
    }
    let mut config = settings(&dir, child_script(&dir, &script), None);
    config.health = Some(health.clone());
    serve_with(&fake, config, &log, move |serve| {
        serve.health = Some(health);
        serve.test_signals = Some(signals);
    })
    .await;
    let shown = metrics.lock().unwrap().clone();
    assert!(shown.lines().any(|l| l == "claude_code_self_hosted_runner_session_start_hook_errors_total 1"), "{shown}");
    let idle = shown
        .lines()
        .find_map(|l| l.strip_prefix("claude_code_self_hosted_runner_session_idle_seconds{session_id=\"session_idle\",client_platform=\"unknown\"} "))
        .unwrap_or_else(|| panic!("no idle series: {shown}"));
    let seconds: f64 = idle.parse().unwrap();
    assert!((1.0..30.0).contains(&seconds), "{shown}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn only_the_last_session_to_end_while_stopping_wakes_the_poll() {
    let shared = Mutex::new(Shared::default());
    let start = |ids: &[&str]| {
        let mut guard = shared.lock().unwrap();
        for id in ids {
            guard.active.insert(id.to_string(), Arc::new(Abort::default()));
        }
    };
    start(&["a", "b"]);
    assert!(!session_ended(&shared, "a", false, false, None), "a session ending mid-run woke the poll");
    assert!(!session_ended(&shared, "b", false, false, None), "the last session ending while running woke the poll");
    start(&["c", "d"]);
    shared.lock().unwrap().stopping = Some(Stopping::Retire);
    assert!(!session_ended(&shared, "c", false, false, None), "a session ending with another attached woke the poll");
    assert!(session_ended(&shared, "d", false, false, None), "the last session ending at the retire time did not wake the poll");
    start(&["e"]);
    shared.lock().unwrap().stopping = Some(Stopping::Shutdown);
    assert!(session_ended(&shared, "e", false, false, None), "the last session ending in a deferred shutdown did not wake the poll");
}

#[test]
fn a_wake_spent_at_the_loop_head_does_not_cut_the_next_interval_short() {
    use futures_util::FutureExt;
    let wake = Notify::new();
    wake.notify_one();
    consume_wake(&wake);
    assert!(wake.notified().now_or_never().is_none(), "a consumed wake still cut the sleep short");
    consume_wake(&wake);
    wake.notify_one();
    assert!(wake.notified().now_or_never().is_some(), "a wake during the poll was lost");
}

#[test]
fn a_retire_cuts_only_a_held_open_poll() {
    let stop = CancellationToken::new();
    let cut = stop.child_token();
    cut.cancel();
    assert!(!poll_signal(0, &cut, &stop).is_cancelled(), "a regular poll was cut by the retire");
    assert!(poll_signal(LONG_POLL_MAX_S, &cut, &stop).is_cancelled());
    stop.cancel();
    assert!(poll_signal(0, &cut, &stop).is_cancelled());
}
