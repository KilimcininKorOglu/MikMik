use super::super::health::State;
use super::*;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

fn connector(host: &str, port: u16) -> Connector {
    Connector { host: host.into(), port, provider: "ghe".into(), id: 42, ca_file: None, rewrite: None }
}

#[test]
fn the_scm_options_and_addresses_follow_the_reference() {
    assert_eq!(parse_host("ghe.example.com"), Ok(("ghe.example.com".into(), 443)));
    assert_eq!(parse_host("ghe.example.com:8443"), Ok(("ghe.example.com".into(), 8443)));
    assert_eq!(parse_host("[::1]:9"), Ok(("[::1]".into(), 9)));
    assert_eq!(parse_host("ghe:0"), Err("--scm-connector-host port must be an integer in [1, 65535]".into()));
    assert_eq!(parse_host("ghe:08"), Err("--scm-connector-host port must be an integer in [1, 65535]".into()));
    assert_eq!(parse_host(":443"), Err("--scm-connector-host: hostname must be a bare hostname or [v6] literal".into()));
    assert_eq!(parse_host("https://ghe"), Err("--scm-connector-host expects a bare hostname (e.g. ghe.example.com[:443]), not a URL".into()));
    assert_eq!(parse_rewrite("GHE.example.com=10.0.0.5:8443"), Ok(("ghe.example.com".into(), "10.0.0.5".into(), 8443)));
    assert_eq!(parse_rewrite("ghe="), Err("--scm-connector-host-rewrite requires <from>=<to_host:to_port>".into()));
    assert_eq!(parse_rewrite("ghe=https://x"), Err("--scm-connector-host-rewrite expects bare hostnames, not URLs".into()));
    assert_eq!(tunnel_url("https://api.anthropic.com/", &connector("ghe.example.com", 443)), "wss://api.anthropic.com/v1/code/scm-connectors/ghe/42/tunnel");
    assert_eq!(path_refusal(Some("x")), Some("path must start with /"));
    assert_eq!(path_refusal(Some("/@evil")), Some("path must not start with /@"));
    assert_eq!(path_refusal(Some("/a\\b")), Some("path must not contain backslash"));
    assert_eq!(path_refusal(Some("/api/v3?per_page=1")), None);
    assert_eq!(target_url("ghe.example.com", 443, "/api/v3?per_page=1").unwrap().as_str(), "https://ghe.example.com/api/v3?per_page=1");
    let mut rewritten = connector("GHE.example.com", 443);
    rewritten.rewrite = Some(("ghe.example.com".into(), "10.0.0.5".into(), 8443));
    assert_eq!(dial(&rewritten), ("10.0.0.5".into(), 8443));
}

struct Server {
    stream: tokio::net::TcpStream,
}

impl Server {
    async fn accept(listener: &tokio::net::TcpListener) -> (Server, String) {
        use base64::Engine;
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut head = Vec::new();
        let mut byte = [0u8; 1];
        while !head.ends_with(b"\r\n\r\n") {
            stream.read_exact(&mut byte).await.unwrap();
            head.push(byte[0]);
        }
        let head = String::from_utf8(head).unwrap();
        let key = head.lines().find_map(|l| l.strip_prefix("Sec-WebSocket-Key: ")).unwrap().trim().to_string();
        let digest = ring::digest::digest(&ring::digest::SHA1_FOR_LEGACY_USE_ONLY, format!("{key}258EAFA5-E914-47DA-95CA-C5AB0DC85B11").as_bytes());
        let accept = base64::engine::general_purpose::STANDARD.encode(digest.as_ref());
        stream.write_all(format!("HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n").as_bytes()).await.unwrap();
        (Server { stream }, head)
    }

    async fn frame(&mut self, opcode: u8, payload: &[u8]) {
        let mut out = vec![0x80 | opcode];
        match payload.len() {
            n if n < 126 => out.push(n as u8),
            n => {
                out.push(126);
                out.extend_from_slice(&(n as u16).to_be_bytes());
            }
        }
        out.extend_from_slice(payload);
        self.stream.write_all(&out).await.unwrap();
    }

    async fn text(&mut self, message: Value) {
        self.frame(0x1, message.to_string().as_bytes()).await;
    }

    async fn read(&mut self) -> Value {
        let mut header = [0u8; 2];
        self.stream.read_exact(&mut header).await.unwrap();
        let mut len = u64::from(header[1] & 0x7f);
        if len == 126 {
            let mut more = [0u8; 2];
            self.stream.read_exact(&mut more).await.unwrap();
            len = u64::from(u16::from_be_bytes(more));
        } else if len == 127 {
            let mut more = [0u8; 8];
            self.stream.read_exact(&mut more).await.unwrap();
            len = u64::from_be_bytes(more);
        }
        let mut mask = [0u8; 4];
        self.stream.read_exact(&mut mask).await.unwrap();
        let mut payload = vec![0u8; len as usize];
        self.stream.read_exact(&mut payload).await.unwrap();
        for (i, b) in payload.iter_mut().enumerate() {
            *b ^= mask[i % 4];
        }
        serde_json::from_slice(&payload).unwrap()
    }
}

#[tokio::test]
async fn the_tunnel_answers_anthropics_requests_and_stands_by_for_another_orchestrator() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let api = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    let closed = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let scm_port = closed.local_addr().unwrap().port();
    drop(closed);
    let state: Shared = Arc::new(Mutex::new(State::new("uuid", "host", "pool")));
    let log = Log::quiet();
    let stop = CancellationToken::new();
    let task = start(connector("127.0.0.1", scm_port), &api, "secret-value".into(), state.clone(), log.clone(), stop.clone());

    let (mut server, head) = Server::accept(&listener).await;
    assert!(head.starts_with("GET /v1/code/scm-connectors/ghe/42/tunnel HTTP/1.1\r\n"), "{head}");
    assert!(head.contains("\r\nAuthorization: Bearer secret-value\r\n"), "{head}");
    assert!(!head.to_lowercase().contains("sec-websocket-protocol"), "no subprotocol: {head}");
    server.text(json!({"httpRequest": {"requestId": "r1", "port": 1, "path": "/x"}})).await;
    server.text(json!({"httpRequest": {"requestId": "r2", "path": "//evil"}})).await;
    server.text(json!({"httpRequest": {"requestId": "r3", "path": "/x", "method": "trace"}})).await;
    server.text(json!({"wsOpen": {"tunnelId": "t1"}})).await;
    server.text(json!({"ptyOpen": {"tunnelId": "t2"}})).await;
    server.text(json!({"httpRequest": {"requestId": "r4", "path": "/api/v3"}})).await;
    let mut answers = Vec::new();
    for _ in 0..6 {
        answers.push(server.read().await);
    }
    let error_of = |id: &str| answers.iter().find(|a| a["httpError"]["requestId"] == id).map(|a| a["httpError"]["errorMessage"].as_str().unwrap().to_string());
    assert_eq!(error_of("r1").as_deref(), Some(format!("port 1 does not match this connector's configured port {scm_port}").as_str()));
    assert_eq!(error_of("r2").as_deref(), Some("path must not start with // (scheme-relative)"));
    assert_eq!(error_of("r3").as_deref(), Some("method not allowed"));
    assert!(error_of("r4").is_some(), "{answers:?}");
    assert!(answers.contains(&json!({"wsError": {"tunnelId": "t1", "errorMessage": "WebSocket tunnel is not supported by the SCM connector"}})));
    assert!(answers.contains(&json!({"ptyError": {"tunnelId": "t2", "errorMessage": "PTY tunnel is not supported by the SCM connector"}})));
    {
        let held = state.lock().unwrap();
        let scm = held.scm.as_ref().unwrap();
        assert!(scm.connected);
        assert!(scm.last_error.as_deref().is_some_and(|e| e.starts_with("forward to 127.0.0.1: ")), "{:?}", scm.last_error);
        let page: Value = serde_json::from_str(&held.healthz()).unwrap();
        assert_eq!(page["scm_connector_connected"], json!(true));
        assert_eq!(page["scm_connector"]["requests_forwarded"], json!(0));
    }

    let mut close = 4003u16.to_be_bytes().to_vec();
    close.extend_from_slice(b"held");
    server.frame(0x8, &close).await;
    let standby = "[runner:scm-connector] standby (close code 4003): another orchestrator holds connector 42; retrying in 30s";
    for _ in 0..100 {
        if log.lines().iter().any(|l| l == standby) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let lines = log.lines();
    assert!(lines.contains(&format!("[runner:scm-connector] starting provider=ghe connector_id=42 url=ws://127.0.0.1:{}/v1/code/scm-connectors/ghe/42/tunnel", listener.local_addr().unwrap().port())), "{lines:?}");
    assert!(lines.contains(&format!("[runner:scm-connector] connected provider=ghe connector_id=42 forward=127.0.0.1:{scm_port}")), "{lines:?}");
    assert!(lines.iter().any(|l| l == standby), "{lines:?}");
    assert!(!lines.iter().any(|l| l.contains("closed code=4003")), "{lines:?}");
    {
        let held = state.lock().unwrap();
        let scm = held.scm.as_ref().unwrap();
        assert!(!scm.connected);
        assert_eq!(scm.reconnects, 1);
        assert!(held.metrics(0.0).contains("claude_code_self_hosted_orchestrator_scm_connector_connected 0\n"));
    }
    stop.cancel();
    task.await.unwrap();
    assert!(log.lines().contains(&"[runner:scm-connector] stopped".to_string()));
}

#[tokio::test]
async fn an_open_tunnel_is_pinged_at_each_interval() {
    assert_eq!(PING_MS, 30_000);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let api = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    let state: Shared = Arc::new(Mutex::new(State::new("uuid", "host", "pool")));
    let stop = CancellationToken::new();
    let task = start_pinging(connector("127.0.0.1", 9), &api, "s".into(), state, Log::quiet(), stop.clone(), Duration::from_millis(200));
    let (mut server, _) = Server::accept(&listener).await;
    let opened = Instant::now();
    for _ in 0..2 {
        let mut header = [0u8; 2];
        tokio::time::timeout(Duration::from_secs(10), server.stream.read_exact(&mut header)).await.expect("a ping within the interval").unwrap();
        assert_eq!(header[0], 0x89, "a final ping frame");
        assert_eq!(header[1], 0x80, "masked, no payload");
        let mut mask = [0u8; 4];
        server.stream.read_exact(&mut mask).await.unwrap();
    }
    assert!(opened.elapsed() >= Duration::from_millis(300), "pings wait for their interval");
    stop.cancel();
    task.await.unwrap();
}
