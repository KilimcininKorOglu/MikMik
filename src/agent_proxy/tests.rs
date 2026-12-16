use super::relay::{self, CarriesOnly, Config, Limits};
use super::*;
use base64::Engine;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

#[derive(Default, Debug, Clone)]
struct Seen {
    upgrade: String,
    frames: Vec<(Vec<u8>, u64, u64)>,
}

#[derive(Clone, Copy)]
enum Upstream {
    Echo,
    Refuse,
    Silent,
}

async fn read_head(sock: &mut TcpStream) -> String {
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        if sock.read(&mut byte).await.unwrap_or(0) == 0 {
            break;
        }
        head.push(byte[0]);
    }
    String::from_utf8_lossy(&head).into_owned()
}

async fn read_frame(sock: &mut TcpStream) -> Option<(u8, Vec<u8>)> {
    let mut head = [0u8; 2];
    sock.read_exact(&mut head).await.ok()?;
    let mut len = (head[1] & 0x7f) as usize;
    if len == 126 {
        let mut ext = [0u8; 2];
        sock.read_exact(&mut ext).await.ok()?;
        len = u16::from_be_bytes(ext) as usize;
    } else if len == 127 {
        let mut ext = [0u8; 8];
        sock.read_exact(&mut ext).await.ok()?;
        len = u64::from_be_bytes(ext) as usize;
    }
    let mut mask = [0u8; 4];
    sock.read_exact(&mut mask).await.ok()?;
    let mut payload = vec![0u8; len];
    sock.read_exact(&mut payload).await.ok()?;
    for (at, byte) in payload.iter_mut().enumerate() {
        *byte ^= mask[at % 4];
    }
    Some((head[0] & 0x0f, payload))
}

async fn write_frame(sock: &mut TcpStream, payload: &[u8]) {
    let mut frame = vec![0x82];
    if payload.len() < 126 {
        frame.push(payload.len() as u8);
    } else {
        frame.push(126);
        frame.extend_from_slice(&(payload.len() as u16).to_be_bytes());
    }
    frame.extend_from_slice(payload);
    let _ = sock.write_all(&frame).await;
}

async fn next_tunnel_frame(sock: &mut TcpStream) -> Option<(Vec<u8>, u64, u64)> {
    loop {
        let (opcode, payload) = read_frame(sock).await?;
        if opcode == 0x2 {
            let parsed = relay::parse_frame(&payload)?;
            if parsed.1 == 0 && parsed.0.is_empty() {
                continue;
            }
            return Some(parsed);
        }
    }
}

async fn upstream(mode: Upstream) -> (u16, Arc<AtomicUsize>, Arc<std::sync::Mutex<Vec<Seen>>>) {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let upgrades = Arc::new(AtomicUsize::new(0));
    let seen: Arc<std::sync::Mutex<Vec<Seen>>> = Arc::default();
    let (count, log) = (upgrades.clone(), seen.clone());
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let (count, log) = (count.clone(), log.clone());
            tokio::spawn(async move {
                let head = read_head(&mut sock).await;
                let key = head.lines().find_map(|l| l.strip_prefix("Sec-WebSocket-Key: ")).unwrap_or_default().trim().to_string();
                let digest = ring::digest::digest(&ring::digest::SHA1_FOR_LEGACY_USE_ONLY, format!("{key}258EAFA5-E914-47DA-95CA-C5AB0DC85B11").as_bytes());
                let accept = base64::engine::general_purpose::STANDARD.encode(digest.as_ref());
                let _ = sock.write_all(format!("HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n").as_bytes()).await;
                count.fetch_add(1, Ordering::SeqCst);
                let index = {
                    let mut log = log.lock().unwrap();
                    log.push(Seen { upgrade: head, frames: Vec::new() });
                    log.len() - 1
                };
                loop {
                    let Some(frame) = next_tunnel_frame(&mut sock).await else { return };
                    log.lock().unwrap()[index].frames.push(frame.clone());
                    match (frame.1, mode) {
                        (1, Upstream::Silent) => {}
                        (1, _) => write_frame(&mut sock, &relay::control_frame(2, 2)).await,
                        (4, _) => {}
                        (0, Upstream::Refuse) => write_frame(&mut sock, &relay::data_frame(b"HTTP/1.1 403 Forbidden\r\n\r\n")).await,
                        (0, Upstream::Echo) if frame.0.starts_with(b"CONNECT ") => write_frame(&mut sock, &relay::data_frame(b"HTTP/1.1 200 Connection Established\r\n\r\n")).await,
                        (0, Upstream::Echo) => {
                            let mut reply = b"echo:".to_vec();
                            reply.extend_from_slice(&frame.0);
                            write_frame(&mut sock, &relay::data_frame(&reply)).await;
                            write_frame(&mut sock, &relay::control_frame(3, 0)).await;
                        }
                        _ => {}
                    }
                }
            });
        }
    });
    (port, upgrades, seen)
}

fn config(port: u16, carries_only: Option<CarriesOnly>, secret: Option<&str>) -> Config {
    Config {
        ws_url: format!("ws://127.0.0.1:{port}/v1/code/agent-proxy/ws"),
        session_id: "cse_test".into(),
        token: Arc::new(|| "tok-1".to_string()),
        selective: None,
        carries_only,
        caller_secret: secret.map(str::to_string),
        may_send: None,
        status: Arc::new(Map::new),
        limits: Limits { open_timeout: Duration::from_millis(1500), ..Limits::default() },
    }
}

async fn read_all(sock: &mut TcpStream) -> String {
    let mut out = Vec::new();
    let _ = tokio::time::timeout(Duration::from_secs(5), sock.read_to_end(&mut out)).await;
    String::from_utf8_lossy(&out).into_owned()
}

async fn read_until(sock: &mut TcpStream, needle: &str) -> String {
    let mut out = Vec::new();
    let mut chunk = [0u8; 1024];
    while !String::from_utf8_lossy(&out).contains(needle) {
        match tokio::time::timeout(Duration::from_secs(5), sock.read(&mut chunk)).await {
            Ok(Ok(n)) if n > 0 => out.extend_from_slice(&chunk[..n]),
            _ => break,
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[tokio::test]
async fn a_connect_is_carried_over_the_tunnel_protocol_and_its_socket_is_reused() {
    let (port, upgrades, seen) = upstream(Upstream::Echo).await;
    let relay = relay::start(config(port, None, None), None).await.unwrap();
    for round in 0..2 {
        let mut client = TcpStream::connect(("127.0.0.1", relay.port)).await.unwrap();
        client.write_all(b"CONNECT example.com:443 HTTP/1.1\r\nHost: example.com:443\r\n\r\n").await.unwrap();
        let answer = read_until(&mut client, "\r\n\r\n").await;
        assert_eq!(answer, "HTTP/1.1 200 Connection Established\r\n\r\n", "round {round}");
        client.write_all(b"ping").await.unwrap();
        assert_eq!(read_all(&mut client).await, "echo:ping", "round {round}");
    }
    relay.stop();
    assert_eq!(upgrades.load(Ordering::SeqCst), 1, "the second CONNECT reused the first socket");
    let seen = seen.lock().unwrap().clone();
    let upgrade = &seen[0].upgrade;
    assert!(upgrade.starts_with("GET /v1/code/agent-proxy/ws HTTP/1.1\r\n"), "{upgrade}");
    assert!(upgrade.contains("\r\nContent-Type: application/proto\r\n") && upgrade.contains("\r\nAuthorization: Bearer tok-1\r\n"), "{upgrade}");
    let frames = &seen[0].frames;
    assert_eq!((frames[0].1, frames[0].2), (1, 2), "HELLO v2 first");
    let proof = base64::engine::general_purpose::STANDARD.encode("cse_test:tok-1");
    assert_eq!(
        String::from_utf8_lossy(&frames[1].0),
        format!("CONNECT example.com:443 HTTP/1.1\r\nProxy-Authorization: Basic {proof}\r\nX-Agent-Proxy-Client-Process: <non-linux>\r\n\r\n")
    );
    assert_eq!(frames[2].0, b"ping");
    assert_eq!(frames[3].1, 4, "the relay answers the server's FIN with FIN_ACK");
    assert!(String::from_utf8_lossy(&frames[4].0).starts_with("CONNECT example.com:443 HTTP/1.1\r\n"));
}

#[tokio::test]
async fn the_built_in_gh_relay_wants_its_secret_and_carries_only_the_github_api() {
    let (port, upgrades, _) = upstream(Upstream::Echo).await;
    let only = CarriesOnly { hosts: vec!["api.github.com".into()], ports: vec![443] };
    let relay = relay::start(config(port, Some(only), Some("s3cret")), None).await.unwrap();
    let mut client = TcpStream::connect(("127.0.0.1", relay.port)).await.unwrap();
    client.write_all(b"CONNECT api.github.com:443 HTTP/1.1\r\n\r\n").await.unwrap();
    let answer = read_all(&mut client).await;
    assert!(answer.starts_with("HTTP/1.1 407 Proxy Authentication Required\r\nProxy-Authenticate: Basic realm=\"agent-proxy relay\"\r\n"), "{answer}");
    assert!(answer.ends_with("agent-proxy relay: this port serves only the session that started it, and this request did not present that session's secret.\n"));
    let auth = base64::engine::general_purpose::STANDARD.encode("gh:s3cret");
    for (target, code) in [("example.com:443", "403 Forbidden"), ("api.github.com:8443", "403 Forbidden"), ("api.github.com:0", "400 Bad Request")] {
        let mut client = TcpStream::connect(("127.0.0.1", relay.port)).await.unwrap();
        client.write_all(format!("CONNECT {target} HTTP/1.1\r\nProxy-Authorization: Basic {auth}\r\n\r\n").as_bytes()).await.unwrap();
        let answer = read_all(&mut client).await;
        assert!(answer.starts_with(&format!("HTTP/1.1 {code}\r\n")), "{target}: {answer}");
    }
    let mut client = TcpStream::connect(("127.0.0.1", relay.port)).await.unwrap();
    client.write_all(b"CONNECT example.com:443 HTTP/1.1\r\n\r\n").await.unwrap();
    let mut client = TcpStream::connect(("127.0.0.1", relay.port)).await.unwrap();
    client.write_all(format!("CONNECT API.GitHub.com:443 HTTP/1.1\r\nProxy-Authorization: Basic {auth}\r\n\r\n").as_bytes()).await.unwrap();
    assert_eq!(read_until(&mut client, "\r\n\r\n").await, "HTTP/1.1 200 Connection Established\r\n\r\n");
    relay.stop();
    assert_eq!(upgrades.load(Ordering::SeqCst), 1, "only the carried host reached upstream");
}

#[tokio::test]
async fn refusals_reach_the_client_in_the_relays_words() {
    let (port, _, _) = upstream(Upstream::Refuse).await;
    let relay = relay::start(config(port, None, None), None).await.unwrap();
    let mut client = TcpStream::connect(("127.0.0.1", relay.port)).await.unwrap();
    client.write_all(b"CONNECT blocked.example:443 HTTP/1.1\r\n\r\n").await.unwrap();
    assert_eq!(read_until(&mut client, "\r\n\r\n").await, "HTTP/1.1 403 Forbidden\r\n\r\n");
    let mut client = TcpStream::connect(("127.0.0.1", relay.port)).await.unwrap();
    client.write_all(b"GET http://example.com/ HTTP/1.1\r\n\r\n").await.unwrap();
    assert!(read_all(&mut client).await.starts_with("HTTP/1.1 405 Method Not Allowed\r\n"));
    relay.stop();

    let (port, _, _) = upstream(Upstream::Silent).await;
    let relay = relay::start(config(port, None, None), None).await.unwrap();
    let mut client = TcpStream::connect(("127.0.0.1", relay.port)).await.unwrap();
    client.write_all(b"CONNECT example.com:443 HTTP/1.1\r\n\r\n").await.unwrap();
    let answer = read_all(&mut client).await;
    assert!(answer.starts_with("HTTP/1.1 502 Bad Gateway\r\n"), "{answer}");
    assert!(answer.ends_with("agent-proxy relay: requires tunnel protocol v2; the server did not acknowledge the negotiation (no HELLO_ACK within 1500ms) \u{2014} server too old or connection broken\n"), "{answer}");
    relay.stop();

    let relay = relay::start(config(1, None, None), None).await.unwrap();
    let mut client = TcpStream::connect(("127.0.0.1", relay.port)).await.unwrap();
    client.write_all(b"CONNECT example.com:443 HTTP/1.1\r\n\r\n").await.unwrap();
    let answer = read_all(&mut client).await;
    assert!(answer.contains("agent-proxy relay: could not open the WebSocket tunnel to the CCR agent-proxy ("), "{answer}");
    assert!(answer.ends_with(") after 3 attempts\n"), "{answer}");
    relay.stop();
}

#[test]
fn tunnel_frames_round_trip() {
    assert_eq!(relay::control_frame(1, 2), [16, 1, 24, 2]);
    assert_eq!(relay::control_frame(4, 0), [16, 4]);
    let long = vec![7u8; 300];
    let frame = relay::data_frame(&long);
    assert_eq!(&frame[..3], &[10, 0xac, 0x02]);
    assert_eq!(relay::parse_frame(&frame), Some((long, 0, 0)));
    assert_eq!(relay::parse_frame(&[16, 2, 24, 2]), Some((Vec::new(), 2, 2)));
    assert_eq!(relay::parse_frame(&[10, 5, 1]), None);
}

#[test]
fn the_secret_is_checked_from_the_proxy_authorization_header() {
    let header = |login: &str| format!("CONNECT a:443 HTTP/1.1\r\nproxy-authorization:  Basic {}\r\n", base64::engine::general_purpose::STANDARD.encode(login));
    assert!(secret_proves(&header("gh:abc"), "abc"));
    assert!(!secret_proves(&header("gh:abd"), "abc"));
    assert!(!secret_proves("CONNECT a:443 HTTP/1.1\r\n", "abc"));
    assert!(!secret_proves(&header("gh:"), ""));
}

#[test]
fn the_standin_shim_execs_claude_codes_gh_api_with_the_relay_port() {
    let shim = standin_shim(&["/opt/claude".into()], "51234", "/h/.claude/ccr/ca-bundle.crt", &Ghes::Listed(Vec::new()));
    assert_eq!(
        shim,
        "#!/bin/sh\n# Claude Code gh stand-in shim (auto-generated; per-session).\n# No GitHub CLI was found on this machine when this session started,\n# so gh here is Claude Code's own implementation of `gh api`: REST\n# requests to github.com through the session's GitHub proxy. It reads\n# no GitHub token from the environment and sends none.\nexec '/opt/claude' '--gh-standin' '51234' '/h/.claude/ccr/ca-bundle.crt' -- \"$@\"\n"
    );
    let shim = standin_shim(&["/opt/claude".into()], "standalone-proxy", "/b", &Ghes::Listed(vec!["ghe.acme.com".into()]));
    assert!(shim.contains("# requests to github.com and the hosts named below through the session's GitHub proxy."));
    assert!(shim.ends_with("exec '/opt/claude' '--gh-standin' 'standalone-proxy' '/b' '--hosts=ghe.acme.com' -- \"$@\"\n"));
    assert!(standin_shim(&["c".into()], "1", "/b", &Ghes::Any).contains("'--any-host' -- \"$@\""));
}

#[test]
fn governed_git_routing_replaces_its_own_block_in_the_sessions_git_config() {
    let dir = std::env::temp_dir().join(format!("agent-proxy-git-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("gitconfig");
    std::fs::write(&file, "[user]\n\tname = A").unwrap();
    let hosts = vec!["github.com".to_string(), "ghe.acme.com".to_string()];
    assert_eq!(write_git_config(&file, "http://127.0.0.1:4000", Path::new("/c/ca.crt"), &hosts, true), Ok(true));
    assert_eq!(write_git_config(&file, "http://127.0.0.1:4001", Path::new("/c/ca.crt"), &hosts, false), Ok(true));
    let text = std::fs::read_to_string(&file).unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(
        text,
        "[user]\n\tname = A\n# >>> claude agent-proxy governed-git (auto-generated; do not edit) >>>\n[http \"https://github.com/\"]\n\tproxy = http://127.0.0.1:4001\n\tsslCAInfo = /c/ca.crt\n\tproactiveAuth = none\n[credential \"https://github.com/\"]\n\tinteractive = false\n[http \"https://ghe.acme.com/\"]\n\tproxy = http://127.0.0.1:4001\n\tsslCAInfo = /c/ca.crt\n\tproactiveAuth = none\n\textraHeader =\n\tcookieFile =\n[credential \"https://ghe.acme.com/\"]\n\thelper =\n\thelper = \"!f() { case $1 in get) echo quit=true ;; esac; }; f\"\n\tinteractive = false\n# <<< claude agent-proxy governed-git <<<\n"
    );
}

#[test]
fn the_prompt_line_for_a_runners_built_in_gh() {
    let state = State { gh_standin: true, governed_git_tools: true, gh_only: true, no_jq: true, ..State::default() };
    let variant = gh_variant(&state).unwrap();
    assert_eq!(variant, "builtin-api+no-jq+runner+gh-only");
    assert_eq!(
        gh_line(&variant).unwrap(),
        "`gh` here is Claude Code's built-in GitHub client, not the GitHub CLI (none was found on this machine when the session started). `gh api <REST endpoint>` works against github.com, through this session's GitHub proxy, which adds the session's GitHub sign-in if it has one (run `gh api --help` for its flags). Other gh commands are not available: use `gh api` (the error from a common one, such as `gh pr view` or `gh run list`, names its `gh api` form). `--jq` is unavailable because jq is not installed: run without it and pipe the output to a JSON tool that is installed. Do not install a GitHub CLI to get other gh commands: one installed during the session is not routed through this proxy and has no GitHub credentials unless the runner's operator provides them."
    );
    assert_eq!(gh_variant(&State::default()), None);
}

#[test]
fn a_served_ca_must_be_certificates_and_nothing_else() {
    let block = "-----BEGIN CERTIFICATE-----\nMIIBWDCB/qADAgECAhQrHT0XfD4tiKC2TYWEscOKCUNMYTAKBggqhkjOPQQDAjAS\n-----END CERTIFICATE-----";
    assert!(served_ca(&format!("{block}\n")).is_ok());
    assert_eq!(served_ca("hello"), Err("ca-cert response contains no certificate"));
    assert_eq!(served_ca(&format!("{block}\n-----BEGIN CERTIFICATE-----\nMII")), Err("ca-cert response has PEM framing outside its certificates (truncated, or not a certificate bundle)"));
}
