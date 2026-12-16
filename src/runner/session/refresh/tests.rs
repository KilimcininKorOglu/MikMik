use super::*;

use tokio::io::{AsyncReadExt, AsyncWriteExt};

fn jwt(claims: Value) -> String {
    use base64::Engine;
    let encode = |v: &Value| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(v.to_string());
    format!("{}.{}.sig", encode(&serde_json::json!({"alg": "none"})), encode(&claims))
}

async fn server(status: u16, body: String) -> (String, tokio::sync::mpsc::UnboundedReceiver<String>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    let (seen_tx, seen) = tokio::sync::mpsc::unbounded_channel();
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else { return };
            let mut head = Vec::new();
            let mut chunk = [0u8; 4096];
            while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                let Ok(n) = stream.read(&mut chunk).await else { break };
                if n == 0 {
                    break;
                }
                head.extend_from_slice(&chunk[..n]);
            }
            let text = String::from_utf8_lossy(&head).into_owned();
            let first = text.lines().next().unwrap_or_default().to_string();
            let bearer = text.lines().find_map(|l| l.strip_prefix("authorization: Bearer ").or_else(|| l.strip_prefix("Authorization: Bearer "))).unwrap_or_default().to_string();
            let _ = seen_tx.send(format!("{first} {bearer}"));
            let reply = format!("HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len());
            let _ = stream.write_all(reply.as_bytes()).await;
        }
    });
    (base, seen)
}

fn now_s() -> f64 {
    now_ms() / 1000.0
}

#[test]
fn a_token_is_refreshed_a_fifth_of_its_life_before_it_ends_at_most_five_minutes() {
    let now = 1_800_000_000_000.0;
    let token = jwt(serde_json::json!({"iat": 1_800_000_000, "exp": 1_800_003_600}));
    let (wait, line) = plan(LABEL, "cse_1", &token, 0.0, false, now).unwrap();
    assert_eq!(wait, 3_300_000.0);
    assert_eq!(line, "[self-hosted-runner-session:token] Scheduled token refresh for sessionId=cse_1 in 55m (expires=2027-01-15T09:00:00.000Z, buffer=300s)");
    let (wait, _) = plan(LABEL, "cse_1", &token, 600_000.0, false, now).unwrap();
    assert_eq!(wait, 2_700_000.0);
    let short = jwt(serde_json::json!({"iat": 1_800_000_000, "exp": 1_800_000_100}));
    let (wait, line) = plan(LABEL, "cse_1", &short, 0.0, false, now).unwrap();
    assert_eq!(wait, 80_000.0);
    assert!(line.ends_with("(expires=2027-01-15T08:01:40.000Z, buffer=20s)"), "{line}");
}

#[test]
fn a_new_token_already_due_waits_instead_of_looping() {
    let now = 1_800_000_000_000.0;
    let token = jwt(serde_json::json!({"iat": 1_799_999_000, "exp": 1_800_000_000}));
    let (wait, line) = plan(LABEL, "cse_1", &token, 0.0, false, now).unwrap();
    assert_eq!(wait, 0.0);
    assert!(line.ends_with("(past or within buffer), refreshing immediately"), "{line}");
    let (wait, line) = plan(LABEL, "cse_1", &token, 0.0, true, now).unwrap();
    assert_eq!(wait, 200_000.0);
    assert!(line.ends_with("(past or within buffer), refreshing in 3m 20s (new token already due; pausing to avoid a loop)"), "{line}");
    let no_iat = jwt(serde_json::json!({"exp": 1_800_000_000}));
    assert_eq!(plan(LABEL, "cse_1", &no_iat, 0.0, true, now).unwrap().0, RETRY_MS);
    assert_eq!(
        plan(LABEL, "cse_1", "opaque-session-token", 0.0, false, now).unwrap_err(),
        "[self-hosted-runner-session:token] Could not decode JWT expiry for sessionId=cse_1, token prefix=opaque-session-\u{2026}, keeping existing timer"
    );
}

fn copier(out: &std::path::Path) -> tokio::process::Child {
    tokio::process::Command::new("sh").arg("-c").arg(format!("cat > '{}'", out.display())).stdin(std::process::Stdio::piped()).spawn().unwrap()
}

#[tokio::test]
async fn transient_refresh_failures_do_not_end_a_running_session_after_several_minutes() {
    let (base, mut seen) = server(503, "{}".into()).await;
    let api = Api::new(&base, Vec::new(), Box::new(|_| {}));
    let issued = jwt(serde_json::json!({"iat": now_s() - 3600.0, "exp": now_s() - 1.0}));
    let delivery = Delivery::new(None);
    let gone = AtomicBool::new(false);
    let log = Log::quiet();
    let refresher = Refresher {
        api: &api, session: "cse_retry", token: issued.clone(), issued: Instant::now(),
        delivery: &delivery, ingress: None, export: false, gone: &gone, log: &log,
    };
    let start = tokio::time::Instant::now();
    tokio::select! {
        _ = refresher.run() => panic!("transient refusal ended refresh"),
        _ = async {
            let expected = format!("POST /v1/code/auth/refresh HTTP/1.1 {issued}");
            let limit = Duration::from_secs(5);
            for attempt in 1..=6 {
                tokio::time::timeout(limit, async {
                    assert_eq!(seen.recv().await.unwrap(), expected);
                    // Leave TCP on real time until the client has processed the 503
                    // and armed its retry timer on this single-threaded runtime.
                    let failure = format!("(failure {attempt})");
                    while !log.lines().iter().any(|line| line.ends_with(&failure)) {
                        tokio::time::sleep(Duration::from_millis(1)).await;
                    }
                }).await.expect("refresh stalled");
                tokio::time::pause();
                tokio::time::advance(Duration::from_secs(60)).await;
                tokio::time::resume();
            }
            assert_eq!(tokio::time::timeout(limit, seen.recv()).await.expect("no retry after six failures").unwrap(), expected);
        } => {}
    }
    assert!(start.elapsed() >= Duration::from_secs(300));
    assert!(!gone.load(Ordering::SeqCst));
}

#[tokio::test]
async fn a_refreshed_token_reaches_the_child_the_token_file_and_is_acknowledged() {
    let dir = std::env::temp_dir().join(format!("claude-refresh-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let issued = jwt(serde_json::json!({"iat": now_s() - 3600.0, "exp": now_s() - 1.0}));
    let fresh = jwt(serde_json::json!({"iat": now_s(), "exp": now_s() + 3600.0}));
    let (base, mut seen) = server(200, serde_json::json!({"token": fresh}).to_string()).await;
    let api = Api::new(&base, Vec::new(), Box::new(|_| {}));
    let out = dir.join("stdin");
    let mut child = copier(&out);
    let delivery = Delivery::new(child.stdin.take());
    let gone = AtomicBool::new(false);
    let log = Log::quiet();
    let ingress = dir.join("config").join(".session_ingress_token.e1");
    let refresher = Refresher { api: &api, session: "cse_1", token: issued.clone(), issued: Instant::now(), delivery: &delivery, ingress: Some(ingress.clone()), export: false, gone: &gone, log: &log };
    let _ = tokio::time::timeout(Duration::from_millis(1500), refresher.run()).await;
    assert_eq!(seen.recv().await.unwrap(), format!("POST /v1/code/auth/refresh HTTP/1.1 {issued}"));
    assert!(seen.try_recv().is_err(), "the fresh token is not refreshed again at once");
    assert_eq!(std::fs::read_to_string(&ingress).unwrap(), fresh);
    let request = {
        let lines = log.lines();
        let pushed = lines.iter().find(|l| l.starts_with("[runner:session] session_token refreshed for cse_1 \u{2014} pushed to child via stdin [shr-token-session_token-")).unwrap();
        pushed.rsplit('[').next().unwrap().trim_end_matches(']').to_string()
    };
    delivery.ack(&format!("{{\"type\":\"control_response\",\"response\":{{\"subtype\":\"success\",\"request_id\":\"{request}\"}}}}"), &log);
    assert!(log.lines().last().unwrap().starts_with(&format!("[runner:session] session_token update {request} acked by child (")), "{:?}", log.lines());
    delivery.close().await;
    child.wait().await.unwrap();
    assert_eq!(std::fs::read_to_string(&out).unwrap(), format!("{{\"type\":\"update_environment_variables\",\"variables\":{{\"CLAUDE_CODE_SESSION_ACCESS_TOKEN\":\"{fresh}\"}},\"request_id\":\"{request}\"}}\n"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_session_the_server_ended_gets_end_session_on_its_stdin() {
    let dir = std::env::temp_dir().join(format!("claude-refresh-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let issued = jwt(serde_json::json!({"iat": now_s() - 3600.0, "exp": now_s() - 1.0}));
    let (base, _seen) = server(409, r#"{"error":{"type":"session_not_active","message":"archived"}}"#.to_string()).await;
    let api = Api::new(&base, Vec::new(), Box::new(|_| {}));
    let out = dir.join("stdin");
    let mut child = copier(&out);
    let delivery = Delivery::new(child.stdin.take());
    let gone = AtomicBool::new(false);
    let log = Log::quiet();
    let refresher = Refresher { api: &api, session: "cse_2", token: issued, issued: Instant::now(), delivery: &delivery, ingress: None, export: false, gone: &gone, log: &log };
    tokio::time::timeout(Duration::from_millis(5000), refresher.run()).await.expect("the refresher stops");
    assert!(gone.load(Ordering::SeqCst));
    assert!(log.lines().contains(&"[runner:session] cse_2 refreshToken says session gone server-side \u{2014} sending end_session to child".to_string()), "{:?}", log.lines());
    delivery.close().await;
    child.wait().await.unwrap();
    assert_eq!(
        std::fs::read_to_string(&out).unwrap(),
        "{\"type\":\"control_request\",\"request_id\":\"runner-session-gone-cse_2\",\"request\":{\"subtype\":\"end_session\",\"reason\":\"session_not_found\"}}\n"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn an_update_the_child_never_acknowledged_is_reported() {
    let delivery = Delivery::new(None);
    delivery.pending.lock().unwrap().push(("shr-token-session_token-7".into(), "session_token", Instant::now() - Duration::from_secs(91)));
    delivery.pending.lock().unwrap().push(("shr-token-session_token-8".into(), "session_token", Instant::now()));
    let log = Log::quiet();
    delivery.sweep("cse_3", &log);
    assert_eq!(log.lines(), vec!["[runner:session] WARNING: session_token update shr-token-session_token-7 for cse_3 was never acked by the child \u{2014} the stdin control channel may be severed (wrapper backgrounding without <&0?). Token rotation is NOT reaching the child; it will 401 at token TTL. See docs/self-hosted-runners-guide.md \u{a7} \"The child must keep the runner's stdin\"."]);
    assert_eq!(delivery.pending.lock().unwrap().len(), 1);
}
