use super::*;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

type Route = dyn Fn(&str, &Value, usize) -> (u16, Value) + Send + Sync;

struct Fake {
    base: String,
    seen: Arc<Mutex<Vec<(String, Value)>>>,
}

impl Fake {
    async fn start(route: Box<Route>) -> Fake {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
        let seen: Arc<Mutex<Vec<(String, Value)>>> = Arc::default();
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
                    let length = head.lines().find_map(|l| l.to_ascii_lowercase().strip_prefix("content-length:").map(|v| v.trim().parse::<usize>().unwrap_or(0))).unwrap_or(0);
                    while buffer.len() < head_end + length {
                        let Ok(n) = stream.read(&mut chunk).await else { return };
                        if n == 0 {
                            break;
                        }
                        buffer.extend_from_slice(&chunk[..n]);
                    }
                    let path = head.lines().next().unwrap_or("").split(' ').nth(1).unwrap_or("").to_string();
                    let body: Value = serde_json::from_slice(&buffer[head_end..(head_end + length).min(buffer.len())]).unwrap_or(Value::Null);
                    let earlier = {
                        let mut log = log.lock().unwrap();
                        let earlier = log.iter().filter(|(p, _)| *p == path).count();
                        log.push((path.clone(), body.clone()));
                        earlier
                    };
                    let (status, answer) = route(&path, &body, earlier);
                    let text = answer.to_string();
                    let reply = format!("HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{text}", text.len());
                    let _ = stream.write_all(reply.as_bytes()).await;
                    let _ = stream.shutdown().await;
                });
            }
        });
        Fake { base, seen }
    }

    fn bodies(&self, path: &str) -> Vec<Value> {
        self.seen.lock().unwrap().iter().filter(|(p, _)| p == path).map(|(_, b)| b.clone()).collect()
    }
}

const POLL: &str = "/v1/code/runners/self-hosted/spawn-hints/poll";
const NACK: &str = "/v1/code/runners/self-hosted/spawn-hints/nack";
const SESSION: &str = "00000000-0000-0000-0000-00000000003a";
const JTI: &str = "11111111-1111-1111-1111-111111111111";

fn work_order() -> String {
    use base64::Engine;
    let claims = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(format!(r#"{{"jti":"{JTI}","ccr:pool_id":"ccpool_1","ccr:spawn_account_email":"dev@example.com"}}"#));
    format!("eyJhbGciOiJub25lIn0.{claims}.sig")
}

fn hint(session: &str, jti: &str) -> Value {
    json!({
        "session_uuid": session,
        "attempt": 1,
        "jti": jti,
        "work_order_jwt": work_order(),
        "spawn_reason": "session_created",
        "metadata": {"size": {"value": "small"}},
        "sources": [{"url": "https://github.com/acme/web", "revision": "main"}],
    })
}

fn queue(hints: Vec<Value>) -> Box<Route> {
    Box::new(move |path, _body, earlier| {
        if path == POLL {
            let given = if earlier == 0 { hints.clone() } else { Vec::new() };
            return (200, json!({"hints": given, "warm_hints": [], "pending_count": 2, "backing_off_count": 1, "circuit_broken_count": 0, "pool_pending_session_count": 3, "pool_active_session_count": 4}));
        }
        if path == NACK {
            return (200, json!({"gave_up": false}));
        }
        (404, json!({}))
    })
}

fn scratch(name: &str) -> PathBuf {
    crate::util::test_kit::scratch(&format!("claude-orchestrator-{name}"))
}

fn hook_script(dir: &Path, body: &str) {
    use std::os::unix::fs::PermissionsExt;
    let path = dir.join("spawn-runner");
    std::fs::write(&path, format!("#!/bin/sh\nenv > \"{}/env-$CLAUDE_RUNNER_ORDER_ID\"\ncat \"$CLAUDE_RUNNER_WORK_ORDER_FILE\" > \"{}/order-$CLAUDE_RUNNER_ORDER_ID\"\n{body}\n", dir.display(), dir.display())).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

fn hook_env(dir: &Path, jti: &str) -> Vec<String> {
    std::fs::read_to_string(dir.join(format!("env-{jti}"))).unwrap_or_default().lines().map(str::to_string).collect()
}

async fn wait_for(log: &Log, needle: &str) {
    for _ in 0..400 {
        if log.lines().iter().any(|l| l.contains(needle)) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("no line with {needle:?}: {:#?}", log.lines());
}

fn at(lines: &[String], needle: &str) -> usize {
    lines.iter().position(|l| l.contains(needle)).unwrap_or_else(|| panic!("no line with {needle:?}: {lines:#?}"))
}

fn strings(args: &[&str]) -> Vec<String> {
    args.iter().map(|a| a.to_string()).collect()
}

async fn serve_with(fake: &Fake, dir: &Path, extra: &[&str], log: &Log, signals: tokio::sync::mpsc::UnboundedReceiver<&'static str>) -> i32 {
    let mut args = vec!["--api-url", &fake.base, "--hooks-dir", dir.to_str().unwrap()];
    args.extend_from_slice(extra);
    let options = parse(&strings(&args)).unwrap();
    let serve_future = serve(Serve {
        options,
        hook_path: dir.join("spawn-runner").to_string_lossy().into_owned(),
        secret: "sk-ant-test-secret".into(),
        pool_id: "ccpool_1".into(),
        orchestrator_uuid: "orch-uuid".into(),
        hostname: "orch-host".into(),
        log: log.clone(),
        poll_interval_ms: 50.0,
        kill_grace_ms: 300.0,
        real_signals: false,
        test_signals: Some(signals),
    });
    match tokio::time::timeout(Duration::from_secs(60), serve_future).await {
        Ok(code) => code,
        Err(_) => panic!("the orchestrator did not stop: {:#?}", log.lines()),
    }
}

#[tokio::test]
async fn give_up_warnings_distinguish_expired_orders_and_retryable_nacks() {
    let fake = Fake::start(Box::new(|path, _, earlier| match path {
        POLL if earlier == 0 => (200, json!({"given_up_count":2, "hints":[hint(SESSION, JTI)]})),
        NACK => (200, json!({"gave_up":true})),
        _ => (200, json!({"hints":[]})),
    })).await;
    let dir = scratch("give-up");
    hook_script(&dir, "exit 1");
    let log = Log::quiet();
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    let recovery = "Once the cause is fixed, a new message can put a session back in the queue, and so can an organization Owner's Retry in the environment's Activity tab (Admin settings → Cloud environments).";
    let watcher = {
        let log = log.clone();
        tokio::spawn(async move {
            wait_for(&log, "stopped trying to start a runner for session=").await;
            tx.send("SIGTERM").unwrap();
        })
    };
    assert_eq!(serve_with(&fake, &dir, &[], &log, rx).await, 0);
    watcher.await.unwrap();
    let lines = log.lines();
    at(&lines, &format!("[runner:warn] Anthropic stopped trying to start a runner for 2 session(s): at least ten tries in a row gave no runner, and on the last none registered within --expected-spawn-seconds. Check that the spawn-runner hook starts runners, and read those runners' logs. {recovery}"));
    at(&lines, &format!("[runner:warn] Anthropic stopped trying to start a runner for session={SESSION}: at least ten tries in a row gave no runner. An earlier line for this session describes the last try. {recovery}"));
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn a_hint_runs_the_spawn_runner_hook_with_the_session_in_its_environment() {
    let fake = Fake::start(queue(vec![hint(SESSION, JTI)])).await;
    let dir = scratch("ok");
    hook_script(&dir, "echo started a runner\nexit 0");
    let log = Log::quiet();
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    let watcher = {
        let log = log.clone();
        tokio::spawn(async move {
            wait_for(&log, "[runner:orchestrator] ok session=").await;
            tx.send("SIGTERM").unwrap();
        })
    };
    let code = serve_with(&fake, &dir, &["--hook-label", "size=small,large", "--agent-proxy-url", "https://proxy.internal:3128"], &log, rx).await;
    watcher.await.unwrap();
    assert_eq!(code, 0);
    let lines = log.lines();
    let dispatching = at(&lines, "[runner:orchestrator] dispatching 1 hint(s) (concurrency=4)");
    let output = at(&lines, "[runner:hook:spawn-runner] started a runner");
    let ok = at(&lines, &format!("[runner:orchestrator] ok session={SESSION} attempt=1 jti={JTI} reason=session_created ("));
    let stopping = at(&lines, "Received shutdown signal, stopping poll loop...");
    assert!(dispatching < output && output < ok && ok < stopping, "{lines:#?}");
    let first = &fake.bodies(POLL)[0];
    assert_eq!(first["orchestrator_uuid"], "orch-uuid");
    assert_eq!(first["hostname"], "orch-host");
    assert_eq!(first["max"], 4);
    assert_eq!(first["expected_spawn_seconds"], 120);
    assert!(first.get("min_idle").is_none());
    let env = hook_env(&dir, JTI);
    for expected in [
        format!("CLAUDE_RUNNER_ORDER_ID={JTI}"),
        "CLAUDE_RUNNER_SESSION_ID=session_011111111111111111111121".to_string(),
        format!("CLAUDE_RUNNER_SESSION_UUID={SESSION}"),
        format!("CLAUDE_CODE_REMOTE_SESSION_UUID={SESSION}"),
        "CLAUDE_RUNNER_ATTEMPT=1".to_string(),
        "CLAUDE_RUNNER_SPAWN_REASON=session_created".to_string(),
        "CLAUDE_RUNNER_POOL_ID=ccpool_1".to_string(),
        "CLAUDE_RUNNER_ACCOUNT_EMAIL=dev@example.com".to_string(),
        "CLAUDE_RUNNER_PRIMARY_REPO_URL=https://github.com/acme/web".to_string(),
        "CLAUDE_RUNNER_PRIMARY_REPO_REVISION=main".to_string(),
        r#"CLAUDE_RUNNER_REPO_SOURCES=[{"url":"https://github.com/acme/web","revision":"main"}]"#.to_string(),
        "CLAUDE_RUNNER_META_SIZE=small".to_string(),
        "SELF_HOSTED_RUNNER_AGENT_PROXY_URL=https://proxy.internal:3128".to_string(),
    ] {
        assert!(env.contains(&expected), "{expected} missing from {env:#?}");
    }
    assert!(!env.iter().any(|l| l.starts_with("CLAUDE_RUNNER_CLIENT_PLATFORM=")), "{env:#?}");
    assert_eq!(std::fs::read_to_string(dir.join(format!("order-{JTI}"))).unwrap(), work_order());
    let order_file = env.iter().find_map(|l| l.strip_prefix("CLAUDE_RUNNER_WORK_ORDER_FILE=")).unwrap();
    assert!(!Path::new(order_file).exists(), "the work order file is removed after the hook");
    assert!(fake.bodies(NACK).is_empty());
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn the_spawn_reason_reaches_the_hook_only_when_the_gate_takes_it() {
    let (lost, refused, absent) = ("44444444-4444-4444-4444-444444444444", "55555555-5555-5555-5555-555555555555", "66666666-6666-6666-6666-666666666666");
    let mut refused_hint = hint("00000000-0000-0000-0000-000000000005", refused);
    refused_hint["spawn_reason"] = json!("Runner Lost!");
    let mut lost_hint = hint("00000000-0000-0000-0000-000000000004", lost);
    lost_hint["spawn_reason"] = json!("runner_lost");
    let mut absent_hint = hint("00000000-0000-0000-0000-000000000006", absent);
    absent_hint.as_object_mut().unwrap().remove("spawn_reason");
    let fake = Fake::start(queue(vec![lost_hint, refused_hint, absent_hint])).await;
    let dir = scratch("reason");
    hook_script(&dir, "exit 0");
    let log = Log::quiet();
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    let watcher = {
        let log = log.clone();
        tokio::spawn(async move {
            for _ in 0..400 {
                if log.lines().iter().filter(|l| l.contains("[runner:orchestrator] ok session=")).count() == 3 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            tx.send("SIGTERM").unwrap();
        })
    };
    let code = serve_with(&fake, &dir, &[], &log, rx).await;
    watcher.await.unwrap();
    assert_eq!(code, 0);
    let reasons = |jti: &str| hook_env(&dir, jti).into_iter().filter(|l| l.starts_with("CLAUDE_RUNNER_SPAWN_REASON=")).collect::<Vec<_>>();
    assert_eq!(reasons(lost), vec!["CLAUDE_RUNNER_SPAWN_REASON=runner_lost".to_string()]);
    assert!(!hook_env(&dir, refused).is_empty() && reasons(refused).is_empty(), "{:#?}", hook_env(&dir, refused));
    assert!(!hook_env(&dir, absent).is_empty() && reasons(absent).is_empty(), "{:#?}", hook_env(&dir, absent));
    let lines = log.lines();
    at(&lines, r#"[runner:orchestrator] spawn-hint spawn_reason rejected by the env-export gate (CLAUDE_RUNNER_SPAWN_REASON left unset): "Runner\u{20}Lost\u{21}" (len=12)"#);
    assert_eq!(lines.iter().filter(|l| l.contains("spawn_reason rejected")).count(), 1, "{lines:#?}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn failed_hooks_are_nacked_with_their_stderr_tail_and_user_message() {
    let other = "22222222-2222-2222-2222-222222222222";
    let refused = "33333333-3333-3333-3333-333333333333";
    let mut large = hint("00000000-0000-0000-0000-000000000002", refused);
    large["metadata"] = json!({"size": {"value": "huge"}});
    let fake = Fake::start(queue(vec![hint(SESSION, JTI), hint("00000000-0000-0000-0000-000000000001", other), large])).await;
    let dir = scratch("nack");
    hook_script(&dir, &format!("if [ \"$CLAUDE_RUNNER_ORDER_ID\" = {JTI} ]; then echo 'user-message: the cluster is full' >&2; echo boom >&2; exit 1; fi\necho fatal >&2\nexit 3"));
    let log = Log::quiet();
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    let watcher = {
        let (log, seen) = (log.clone(), fake.seen.clone());
        tokio::spawn(async move {
            for _ in 0..400 {
                if seen.lock().unwrap().iter().filter(|(p, _)| p == NACK).count() == 3 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            wait_for(&log, "nack session=00000000-0000-0000-0000-000000000001").await;
            tx.send("SIGTERM").unwrap();
        })
    };
    let code = serve_with(&fake, &dir, &["--hook-label", "size=small,large"], &log, rx).await;
    watcher.await.unwrap();
    assert_eq!(code, 0);
    let nacks = fake.bodies(NACK);
    let by = |session: &str| nacks.iter().find(|n| n["session_uuid"] == session).cloned().unwrap_or_else(|| panic!("no nack for {session}: {nacks:#?}"));
    let retryable = by(SESSION);
    assert_eq!(retryable["retryable"], true);
    assert_eq!(retryable["failure_kind"], "SESSION_FAILURE_KIND_SPAWN_HOOK_ERROR");
    assert_eq!(retryable["user_message"], "the cluster is full");
    assert_eq!(retryable["error"], "user-message: the cluster is full\nboom\n");
    assert_eq!(retryable["attempt"], 1);
    let fatal = by("00000000-0000-0000-0000-000000000001");
    assert_eq!(fatal["retryable"], false);
    assert_eq!(fatal["error"], "fatal\n");
    let label = by("00000000-0000-0000-0000-000000000002");
    assert_eq!(label["retryable"], false);
    assert_eq!(label["failure_kind"], "SESSION_FAILURE_KIND_SESSION_CONFIG_ERROR");
    assert_eq!(label["error"], "spawn-runner hook setup failed: the session's label \"size\" has a value that --hook-label does not allow");
    assert_eq!(
        label["user_message"],
        "This environment does not allow the value this session has for \"size\". You can start a new session with another value. Or ask an environment admin to allow this one, then send a new message here."
    );
    assert!(!dir.join(format!("env-{refused}")).exists(), "the hook does not run for a refused label");
    let lines = log.lines();
    at(&lines, &format!("[runner:orchestrator] nack session={SESSION} attempt=1 exit=1 timedOut=false retryable=true reason=session_created: user-message: the cluster is full"));
    at(&lines, "[runner:orchestrator] nack session=00000000-0000-0000-0000-000000000001 attempt=1 exit=3 timedOut=false retryable=false reason=session_created: fatal");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_hook_past_its_timeout_is_stopped_and_nacked_retryably() {
    let fake = Fake::start(queue(vec![hint(SESSION, JTI)])).await;
    let dir = scratch("timeout");
    hook_script(&dir, "sleep 30");
    let log = Log::quiet();
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    let watcher = {
        let seen = fake.seen.clone();
        tokio::spawn(async move {
            let nacked = || seen.lock().unwrap().iter().any(|(p, _)| p == NACK);
            for _ in 0..400 {
                if nacked() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            assert!(nacked(), "no nack reached the service");
            tx.send("SIGTERM").unwrap();
        })
    };
    let code = serve_with(&fake, &dir, &["--hook-timeout", "1", "--expected-spawn-seconds", "10"], &log, rx).await;
    watcher.await.unwrap();
    assert_eq!(code, 0);
    let lines = log.lines();
    let timed_out = at(&lines, &format!("[runner:orchestrator] spawn-runner jti={JTI} timed out after 1000ms, sending SIGTERM to process tree"));
    let nack = at(&lines, &format!("[runner:orchestrator] nack session={SESSION} attempt=1 exit=null timedOut=true retryable=true reason=session_created: spawn-runner hook timed out after 1000ms"));
    assert!(timed_out < nack, "{lines:#?}");
    let body = &fake.bodies(NACK)[0];
    assert_eq!(body["failure_kind"], "SESSION_FAILURE_KIND_SPAWN_TIMEOUT");
    assert_eq!(body["retryable"], true);
    let _ = std::fs::remove_dir_all(&dir);
}

fn gate(dir: &Path) -> String {
    format!("while [ ! -f \"{}/go\" ]; do sleep 0.02; done", dir.display())
}

#[tokio::test]
async fn one_hook_at_a_time_with_a_concurrency_of_one_and_extra_hints_go_back() {
    let second = "44444444-4444-4444-4444-444444444444";
    let fake_dir = scratch("concurrency");
    let overlapped = Arc::new(AtomicBool::new(false));
    let fake = {
        let (marker, overlapped) = (fake_dir.join("running"), overlapped.clone());
        let inner = queue(vec![hint(SESSION, JTI), hint("00000000-0000-0000-0000-000000000004", second)]);
        Fake::start(Box::new(move |path, body, earlier| {
            if path == POLL && marker.exists() {
                overlapped.store(true, Ordering::SeqCst);
            }
            inner(path, body, earlier)
        }))
        .await
    };
    let dir = fake_dir;
    hook_script(&dir, &format!("touch \"{0}/running\"\necho started\n{1}\nrm \"{0}/running\"", dir.display(), gate(&dir)));
    let log = Log::quiet();
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    let watcher = {
        let (log, go) = (log.clone(), dir.join("go"));
        tokio::spawn(async move {
            wait_for(&log, "[runner:hook:spawn-runner] started").await;
            std::fs::write(go, "").unwrap();
            wait_for(&log, "[runner:orchestrator] ok session=").await;
            tx.send("SIGTERM").unwrap();
        })
    };
    let code = serve_with(&fake, &dir, &["--hook-concurrency", "1"], &log, rx).await;
    watcher.await.unwrap();
    assert_eq!(code, 0);
    assert!(!overlapped.load(Ordering::SeqCst), "no poll while the one hook slot is taken");
    assert_eq!(fake.bodies(POLL)[0]["max"], 1);
    let lines = log.lines();
    at(&lines, "[runner:orchestrator] server over-returned hint session=00000000-0000-0000-0000-000000000004 (got 2, max=1) \u{2014} nacking retryably");
    let nack = &fake.bodies(NACK)[0];
    assert_eq!(nack["error"], "orchestrator: server over-returned hints (>max)");
    assert_eq!(nack["retryable"], true);
    assert!(!dir.join(format!("env-{second}")).exists(), "the extra hint's hook never ran");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_sigterm_with_a_shutdown_drain_lets_the_running_hook_finish() {
    let fake = Fake::start(queue(vec![hint(SESSION, JTI)])).await;
    let dir = scratch("drain");
    hook_script(&dir, &format!("echo started\n{}\necho done", gate(&dir)));
    let log = Log::quiet();
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    let watcher = {
        let (log, go) = (log.clone(), dir.join("go"));
        tokio::spawn(async move {
            wait_for(&log, "[runner:hook:spawn-runner] started").await;
            tx.send("SIGTERM").unwrap();
            wait_for(&log, "Received SIGTERM").await;
            std::fs::write(go, "").unwrap();
        })
    };
    let code = serve_with(&fake, &dir, &["--shutdown-drain-sec", "20", "--hook-timeout", "5", "--expected-spawn-seconds", "20"], &log, rx).await;
    watcher.await.unwrap();
    assert_eq!(code, 0);
    let lines = log.lines();
    let received = at(&lines, "Received SIGTERM, stopping poll loop; the poll in flight and running hooks have up to 20s to end...");
    let ended = at(&lines, &format!("[runner:orchestrator] stop: hook ended ok session={SESSION} attempt=1 jti={JTI} ("));
    let summary = at(&lines, " hooks_running=1 started_after_stop=0 handed_back=0 standby_dropped=0 hooks_ok=1 hooks_failed=0 hooks_stopped=0 nacks_failed=0 aborted=0 seconds=");
    assert!(lines[summary].starts_with("[runner:orchestrator] stop summary: poll_in_flight="), "{lines:#?}");
    assert!(received < ended && ended < summary, "{lines:#?}");
    assert!(!lines.iter().any(|l| l.contains("aborted by shutdown")), "{lines:#?}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn sigint_during_the_drain_stops_the_running_hooks_at_once() {
    let fake = Fake::start(queue(vec![hint(SESSION, JTI)])).await;
    let dir = scratch("sigint");
    hook_script(&dir, &format!("echo started\n{}", gate(&dir)));
    let log = Log::quiet();
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    let watcher = {
        let log = log.clone();
        tokio::spawn(async move {
            wait_for(&log, "[runner:hook:spawn-runner] started").await;
            tx.send("SIGTERM").unwrap();
            wait_for(&log, "Received SIGTERM").await;
            tx.send("SIGTERM").unwrap();
        })
    };
    let code = serve_with(&fake, &dir, &["--shutdown-drain-sec", "60", "--hook-timeout", "30", "--expected-spawn-seconds", "60"], &log, rx).await;
    watcher.await.unwrap();
    assert_eq!(code, 0);
    let lines = log.lines();
    let second = at(&lines, "Received a second shutdown signal, stopping what is still running...");
    let stopped = at(&lines, &format!("[runner:orchestrator] spawn-runner jti={JTI} aborted by shutdown, sending SIGTERM to process tree"));
    at(&lines, &format!("[runner:orchestrator] nack failed session={SESSION}: canceled \u{2014} lease expiry will re-admit"));
    let summary = at(&lines, " hooks_running=1 started_after_stop=0 handed_back=0 standby_dropped=0 hooks_ok=0 hooks_failed=0 hooks_stopped=1 nacks_failed=1 aborted=1 seconds=");
    assert!(second < stopped && stopped < summary, "{lines:#?}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn the_health_page_on_127_0_0_1_reports_the_queue_and_the_hooks() {
    let fake = Fake::start(queue(vec![hint(SESSION, JTI)])).await;
    let dir = scratch("health");
    hook_script(&dir, "exit 0");
    let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let log = Log::quiet();
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    let pages = Arc::new(Mutex::new((String::new(), String::new())));
    let watcher = {
        let (log, pages) = (log.clone(), pages.clone());
        tokio::spawn(async move {
            wait_for(&log, "[runner:orchestrator] ok session=").await;
            let get = move |path: &'static str| async move {
                let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", port)).await.unwrap();
                stream.write_all(format!("GET {path} HTTP/1.1\r\nhost: x\r\n\r\n").as_bytes()).await.unwrap();
                let mut text = String::new();
                stream.read_to_string(&mut text).await.unwrap();
                text
            };
            assert!(get("/readyz").await.starts_with("HTTP/1.1 200 OK"));
            let answers = (get("/healthz").await, get("/metrics").await);
            *pages.lock().unwrap() = answers;
            tx.send("SIGTERM").unwrap();
        })
    };
    let port_text = port.to_string();
    let code = serve_with(&fake, &dir, &["--health-port", &port_text, "--health-host", "127.0.0.1"], &log, rx).await;
    watcher.await.unwrap();
    assert_eq!(code, 0);
    at(&log.lines(), &format!("[runner:health] orchestrator /healthz and /metrics listening on 127.0.0.1:{port}"));
    let (healthz, metrics) = pages.lock().unwrap().clone();
    let body: Value = serde_json::from_str(healthz.split("\r\n\r\n").nth(1).unwrap()).unwrap();
    assert_eq!(body["status"], "ok");
    assert_eq!(body["orchestrator_uuid"], "orch-uuid");
    assert_eq!(body["pool_id"], "ccpool_1");
    assert_eq!(body["connected"], true);
    assert_eq!(body["queue_counts"], json!({"pending": 2, "backing_off": 1, "circuit_broken": 0}));
    assert_eq!(body["pool_active_session_count"], 4);
    assert!(body["last_hook_ok_at"].is_string());
    assert!(body["scm_connector"].is_null());
    let keys: Vec<&String> = body.as_object().unwrap().keys().collect();
    assert_eq!(keys.first().map(|k| k.as_str()), Some("status"));
    for series in [
        "claude_code_self_hosted_orchestrator_connected 1",
        "claude_code_self_hosted_orchestrator_queue_pending_sessions 2",
        "claude_code_self_hosted_orchestrator_pool_pending_sessions 3",
        "claude_code_self_hosted_orchestrator_spawn_hooks_total{result=\"ok\"} 1",
        "claude_code_self_hosted_orchestrator_spawn_hook_duration_seconds_count 1",
        "claude_code_self_hosted_orchestrator_poll_errors_total{error_kind=\"transport\"} 0",
        "claude_code_self_hosted_orchestrator_sessions_given_up_total{cause=\"lease_expiry\"} 0",
        "claude_code_self_hosted_orchestrator_session_queue_wait_by_reason_seconds_count{reason=\"none\"} 0",
    ] {
        assert!(metrics.lines().any(|l| l == series), "{series} missing from {metrics}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_rejected_poll_ends_the_orchestrator_with_the_fatal_line() {
    let fake = Fake::start(Box::new(|_path, _body, _earlier| (401, json!({"error": {"type": "authentication_error", "message": "bad secret"}})))).await;
    let dir = scratch("fatal");
    hook_script(&dir, "exit 0");
    let log = Log::quiet();
    let (_tx, rx) = tokio::sync::mpsc::unbounded_channel();
    let code = serve_with(&fake, &dir, &[], &log, rx).await;
    assert_eq!(code, 1);
    let lines = log.lines();
    let fatal = lines.last().unwrap();
    assert!(fatal.starts_with("[runner:fatal] PollSpawnHints rejected (HTTP 401): PollSpawnHints: Authentication failed (401)"), "{lines:#?}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_failed_poll_is_retried_after_a_growing_pause() {
    let fake = Fake::start(Box::new(|path, _body, earlier| {
        if path == POLL && earlier == 0 {
            return (503, json!({}));
        }
        (200, json!({"hints": [], "warm_hints": []}))
    }))
    .await;
    let dir = scratch("retry");
    hook_script(&dir, "exit 0");
    let log = Log::quiet();
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    let watcher = {
        let seen = fake.seen.clone();
        tokio::spawn(async move {
            for _ in 0..400 {
                if seen.lock().unwrap().len() >= 2 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            tx.send("SIGINT").unwrap();
        })
    };
    let code = serve_with(&fake, &dir, &[], &log, rx).await;
    watcher.await.unwrap();
    assert_eq!(code, 0);
    at(&log.lines(), "[runner:orchestrator] poll failed (HTTP 503): Request failed with status code 503 \u{2014} retrying in 1s");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_options_refuse_what_the_reference_refuses() {
    let refuse = |args: &[&str]| parse(&strings(args)).err().unwrap_or_default();
    assert_eq!(refuse(&["--health-host", "0.0.0.0"]), "--health-host must be 127.0.0.1 (leave it out to listen on every network interface)");
    assert_eq!(refuse(&["--hook-label", "size=a", "--hook-label", "size=b"]), "--hook-label names one label twice: give all its values in one flag, as in size=small,large");
    assert!(refuse(&["--hook-label", "Size=a"]).starts_with("--hook-label cannot read \"Size=a\"."));
    assert_eq!(
        refuse(&["--hook-label", "size=a", "b"]),
        "--hook-label takes one argument: put commas between the words, as in size=small,large, and give each label a flag of its own"
    );
    assert_eq!(refuse(&["--hook-concurrency", "0"]), "--hook-concurrency must be an integer in [1, 100], got: 0");
    assert_eq!(refuse(&["--shutdown-drain-sec", "1.5"]), "--shutdown-drain-sec must be a whole number of seconds from 0 to 3600 (0 turns the drain off)");
    assert!(refuse(&["--agent-proxy-url", "http://proxy"]).starts_with("--agent-proxy-url must use https://"));
    let options = parse(&strings(&["--health-host", "127.0.0.1", "--hook-concurrency", "7", "--shutdown-drain-sec", "30", "--no-agent-proxy-session-tokens"])).unwrap();
    assert_eq!(options.health_host.as_deref(), Some("127.0.0.1"));
    assert_eq!(options.hook_concurrency, 7);
    assert_eq!(options.shutdown_drain_ms, 30_000.0);
    assert_eq!(options.hook_env, vec![("SELF_HOSTED_RUNNER_NO_AGENT_PROXY_SESSION_TOKENS".to_string(), "1".to_string())]);
    assert_eq!(
        proxy_authorization_refusal(&strings(&["--proxy-authorization-command", "x"])).unwrap_err(),
        "--proxy-authorization-command is not yet supported with the orchestrator subcommand (only worker runners mint Proxy-Authorization for their egress proxy today). Unset it for the orchestrator process; the runners it spawns can still use it."
    );
    assert_eq!(spawn_margin_warning(&parse(&[]).unwrap()), None);
    let close = parse(&strings(&["--hook-timeout", "100"])).unwrap();
    assert_eq!(spawn_margin_warning(&close).as_deref(), Some("[runner:warn] --expected-spawn-seconds (120s) is less than 40s above --hook-timeout (100s): after a slow poll answer, a second hook may be started for a session whose hook hangs, before the first is killed"));
}
