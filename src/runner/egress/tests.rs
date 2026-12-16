use super::*;

const TARGET: &str = "example.com:443";

async fn upstream(answers: Vec<&'static str>) -> (u16, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let recorded = seen.clone();
    tokio::spawn(async move {
        let mut index = 0;
        loop {
            let Ok((mut stream, _)) = listener.accept().await else { return };
            let answer = answers[index.min(answers.len() - 1)];
            index += 1;
            let recorded = recorded.clone();
            tokio::spawn(async move {
                let head = read_head(&mut stream, 65_536, Vec::new()).await.unwrap();
                let length: usize = header(&head.header_lines, "content-length").and_then(|v| v.parse().ok()).unwrap_or(0);
                let mut body = head.rest.clone();
                let mut chunk = [0u8; 1024];
                while body.len() < length {
                    let n = stream.read(&mut chunk).await.unwrap();
                    if n == 0 {
                        break;
                    }
                    body.extend_from_slice(&chunk[..n]);
                }
                let text = format!("{}\r\n{}\r\n{}", head.start_line, joined(&head.header_lines), String::from_utf8_lossy(&body));
                recorded.lock().unwrap().push(text);
                stream.write_all(answer.as_bytes()).await.unwrap();
                if head.start_line.starts_with("CONNECT") && answer.starts_with("HTTP/1.1 200") {
                    let mut chunk = [0u8; 1024];
                    while let Ok(n) = stream.read(&mut chunk).await {
                        if n == 0 || stream.write_all(&chunk[..n]).await.is_err() {
                            break;
                        }
                    }
                } else {
                    let _ = stream.shutdown().await;
                }
            });
        }
    });
    (port, seen)
}

fn minter(source: Source, port: u16) -> Arc<Minter> {
    Arc::new(Minter::with_timeout(source, &format!("http://127.0.0.1:{port}"), Box::new(|| vec![("PATH".into(), "/usr/bin:/bin".into())]), 5_000))
}

fn loopback(listener: &Listener) -> String {
    let url = reqwest::Url::parse(&listener.url).unwrap();
    format!("Basic {}", base64::engine::general_purpose::STANDARD.encode(format!("{}:{}", url.username(), url.password().unwrap())))
}

async fn exchange(listener: &Listener, request: &str) -> String {
    let mut stream = TcpStream::connect(("127.0.0.1", listener.port)).await.unwrap();
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut answer = Vec::new();
    tokio::time::timeout(Duration::from_secs(10), stream.read_to_end(&mut answer)).await.unwrap().unwrap();
    String::from_utf8_lossy(&answer).into_owned()
}

fn connect_request(listener: &Listener) -> String {
    format!("CONNECT {TARGET} HTTP/1.1\r\nHost: {TARGET}\r\nProxy-Authorization: {}\r\nUser-Agent: probe/1\r\nX-Private: kept-here\r\n\r\n", loopback(listener))
}

#[tokio::test]
async fn every_tunnel_carries_a_value_read_afresh_from_the_file() {
    let dir = std::env::temp_dir().join(format!("claude-egress-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("token");
    std::fs::write(&file, "Bearer first\n").unwrap();
    let (port, seen) = upstream(vec!["HTTP/1.1 200 Connection established\r\n\r\n"]).await;
    let log = Log::quiet();
    let listener = listen(&format!("http://127.0.0.1:{port}"), minter(Source::File(file.to_string_lossy().into_owned()), port), None, log.clone()).await.unwrap();
    assert!(listener.url.starts_with("http://runner:") && listener.url.ends_with(&format!("@127.0.0.1:{}", listener.port)));
    for value in ["first", "second"] {
        std::fs::write(&file, format!("Bearer {value}\n")).unwrap();
        let mut stream = TcpStream::connect(("127.0.0.1", listener.port)).await.unwrap();
        stream.write_all(connect_request(&listener).as_bytes()).await.unwrap();
        let mut ready = [0u8; 39];
        stream.read_exact(&mut ready).await.unwrap();
        assert_eq!(&ready, b"HTTP/1.1 200 Connection Established\r\n\r\n");
        stream.write_all(b"ping").await.unwrap();
        let mut echoed = [0u8; 4];
        stream.read_exact(&mut echoed).await.unwrap();
        assert_eq!(&echoed, b"ping");
    }
    let seen = seen.lock().unwrap().clone();
    assert_eq!(
        seen,
        vec![
            format!("CONNECT {TARGET} HTTP/1.1\r\nHost: {TARGET}\r\nProxy-Authorization: Bearer first\r\nUser-Agent: probe/1\r\n\r\n"),
            format!("CONNECT {TARGET} HTTP/1.1\r\nHost: {TARGET}\r\nProxy-Authorization: Bearer second\r\nUser-Agent: probe/1\r\n\r\n"),
        ]
    );
    listener.close().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_client_without_the_loopback_credentials_gets_the_listeners_challenge() {
    let (port, seen) = upstream(vec!["HTTP/1.1 200 OK\r\n\r\n"]).await;
    let listener = listen(&format!("http://127.0.0.1:{port}"), minter(Source::Command("printf 'Bearer x'".into()), port), None, Log::quiet()).await.unwrap();
    let answer = exchange(&listener, &format!("CONNECT {TARGET} HTTP/1.1\r\nHost: {TARGET}\r\nProxy-Authorization: Basic cnVubmVyOndyb25n\r\n\r\n")).await;
    assert_eq!(answer, "HTTP/1.1 407 Proxy Authentication Required\r\nProxy-Authenticate: Basic realm=\"claude-self-hosted-runner\"\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
    let answer = exchange(&listener, "GET /relative HTTP/1.1\r\nHost: x\r\n\r\n").await;
    assert!(answer.starts_with("HTTP/1.1 400 Bad Request\r\n") && answer.ends_with("\r\n\r\nthis is a forward proxy: expected CONNECT host:port or an absolute-form http:// request\n"), "{answer}");
    let answer = exchange(&listener, &format!("TRACE http://example.com/ HTTP/1.1\r\nProxy-Authorization: {}\r\n\r\n", loopback(&listener))).await;
    assert!(answer.starts_with("HTTP/1.1 405 Method Not Allowed\r\n") && answer.ends_with("TRACE is not forwarded by this proxy\n"), "{answer}");
    assert!(seen.lock().unwrap().is_empty(), "nothing reached the upstream proxy");
}

#[tokio::test]
async fn an_upstream_407_is_answered_by_one_re_mint_with_its_challenge() {
    let (port, seen) = upstream(vec!["HTTP/1.1 407 Proxy Authentication Required\r\nProxy-Authenticate: Bearer realm=\"corp\"\r\nContent-Length: 0\r\n\r\n"]).await;
    let log = Log::quiet();
    let command = r#"printf 'Bearer %s|%s' "${CLAUDE_CODE_PROXY_AUTHENTICATE:-plain}" "$CLAUDE_CODE_PROXY_HOST""#;
    let listener = listen(&format!("http://127.0.0.1:{port}"), minter(Source::Command(command.into()), port), None, log.clone()).await.unwrap();
    let answer = exchange(&listener, &connect_request(&listener)).await;
    assert!(answer.starts_with("HTTP/1.1 502 Bad Gateway\r\n") && answer.ends_with("upstream proxy rejected the runner-minted Proxy-Authorization (407); see the runner log\n"), "{answer}");
    let seen = seen.lock().unwrap().clone();
    assert_eq!(seen.len(), 2, "one re-mint, no more");
    assert!(seen[0].contains("\r\nProxy-Authorization: Bearer plain|127.0.0.1\r\n"), "{}", seen[0]);
    assert!(seen[1].contains("\r\nProxy-Authorization: Bearer Bearer realm=\"corp\"|127.0.0.1\r\n"), "{}", seen[1]);
    assert!(log.lines().contains(&"[runner:egress-proxy] upstream proxy rejected the minted Proxy-Authorization for CONNECT example.com:443 (HTTP/1.1 407 Proxy Authentication Required); answering the client 502".to_string()), "{:?}", log.lines());
}

#[tokio::test]
async fn a_failed_mint_answers_502_and_logs_why() {
    let (port, seen) = upstream(vec!["HTTP/1.1 200 OK\r\n\r\n"]).await;
    let log = Log::quiet();
    let listener = listen(&format!("http://127.0.0.1:{port}"), minter(Source::Command("echo 'no token today' >&2; exit 3".into()), port), None, log.clone()).await.unwrap();
    let answer = exchange(&listener, &connect_request(&listener)).await;
    assert!(answer.starts_with("HTTP/1.1 502 Bad Gateway\r\nContent-Type: text/plain\r\nContent-Length: 63\r\n"), "{answer}");
    assert!(answer.ends_with("\r\n\r\nproxy authorization could not be obtained (see the runner log)\n"), "{answer}");
    assert!(log.lines().contains(&"[runner:egress-proxy] proxy authorization command exited 3: no token today (CONNECT example.com:443 answered 502)".to_string()), "{:?}", log.lines());
    let empty = listen(&format!("http://127.0.0.1:{port}"), minter(Source::Command("printf '  '".into()), port), None, log.clone()).await.unwrap();
    exchange(&empty, &connect_request(&empty)).await;
    assert!(log.lines().contains(&"[runner:egress-proxy] proxy authorization source returned an empty value (CONNECT example.com:443 answered 502)".to_string()), "{:?}", log.lines());
    let missing = listen(&format!("http://127.0.0.1:{port}"), minter(Source::File("/nonexistent/egress/token".into()), port), None, log.clone()).await.unwrap();
    exchange(&missing, &connect_request(&missing)).await;
    assert!(
        log.lines().contains(&"[runner:egress-proxy] proxy authorization file could not be read: ENOENT: no such file or directory, open '/nonexistent/egress/token' (CONNECT example.com:443 answered 502)".to_string()),
        "{:?}",
        log.lines()
    );
    assert!(seen.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_refused_connect_passes_its_status_on_and_a_reflected_value_is_withheld() {
    let (port, _) = upstream(vec!["HTTP/1.1 403 Forbidden\r\nX-Reason: blocked\r\nContent-Length: 10\r\nProxy-Authenticate: Basic\r\n\r\n"]).await;
    let log = Log::quiet();
    let listener = listen(&format!("http://127.0.0.1:{port}"), minter(Source::Command("printf 'Bearer 0123456789abcdef'".into()), port), None, log.clone()).await.unwrap();
    let answer = exchange(&listener, &connect_request(&listener)).await;
    assert_eq!(answer, "HTTP/1.1 403 Forbidden\r\nX-Reason: blocked\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
    assert!(log.lines().contains(&"[runner:egress-proxy] upstream proxy refused CONNECT example.com:443: HTTP/1.1 403 Forbidden".to_string()), "{:?}", log.lines());

    let (port, _) = upstream(vec!["HTTP/1.1 403 Forbidden\r\nX-Echo: token=0123456789abcdef\r\n\r\n"]).await;
    let listener = listen(&format!("http://127.0.0.1:{port}"), minter(Source::Command("printf 'Bearer 0123456789abcdef'".into()), port), None, log.clone()).await.unwrap();
    let answer = exchange(&listener, &connect_request(&listener)).await;
    assert!(answer.starts_with("HTTP/1.1 502 Bad Gateway\r\n") && answer.ends_with("upstream proxy response withheld: its head reflected the runner-minted Proxy-Authorization (see the runner log)\n"), "{answer}");
    assert!(!answer.contains("0123456789abcdef"));
}

#[tokio::test]
async fn a_plain_request_goes_upstream_with_the_value_and_without_hop_by_hop_headers() {
    let (port, seen) = upstream(vec!["HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: keep-alive\r\nProxy-Authentication-Info: x\r\n\r\nok"]).await;
    let listener = listen(&format!("http://127.0.0.1:{port}"), minter(Source::Command("printf 'Bearer plain'".into()), port), None, Log::quiet()).await.unwrap();
    let request = format!(
        "POST http://example.com/x HTTP/1.1\r\nHost: example.com\r\nProxy-Authorization: {}\r\nConnection: keep-alive\r\nTE: trailers\r\nContent-Length: 5\r\n\r\nhello",
        loopback(&listener)
    );
    let answer = exchange(&listener, &request).await;
    assert_eq!(answer, "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok");
    assert_eq!(
        seen.lock().unwrap().clone(),
        vec!["POST http://example.com/x HTTP/1.1\r\nHost: example.com\r\nContent-Length: 5\r\nProxy-Authorization: Bearer plain\r\nConnection: close\r\n\r\nhello".to_string()]
    );
    let chunked = format!("POST http://example.com/x HTTP/1.1\r\nProxy-Authorization: {}\r\nTransfer-Encoding: chunked\r\n\r\n", loopback(&listener));
    assert!(exchange(&listener, &chunked).await.starts_with("HTTP/1.1 501 Not Implemented\r\n"));
    let doubled = format!("POST http://example.com/x HTTP/1.1\r\nProxy-Authorization: {}\r\nContent-Length: 1\r\nContent-Length: 1\r\n\r\nx", loopback(&listener));
    assert!(exchange(&listener, &doubled).await.ends_with("a forwarded request may carry at most one numeric Content-Length\n"));
}

#[test]
fn the_source_and_upstream_are_read_as_the_reference_reads_them() {
    let env = |pairs: &'static [(&'static str, &'static str)]| move |name: &str| pairs.iter().find(|(k, _)| *k == name).map(|(_, v)| v.to_string());
    assert_eq!(configured_in(None, None, &env(&[("HTTPS_PROXY", "http://p:3128")])), Ok(None));
    assert_eq!(
        configured_in(Some(" "), None, &env(&[])).unwrap_err(),
        "--proxy-authorization-command / --proxy-authorization-file must not be empty"
    );
    assert_eq!(
        configured_in(None, None, &env(&[(COMMAND_VARIABLE, "x"), (FILE_VARIABLE, "/f")])).unwrap_err(),
        "set only one of --proxy-authorization-command (SELF_HOSTED_RUNNER_PROXY_AUTHORIZATION_COMMAND) and --proxy-authorization-file (SELF_HOSTED_RUNNER_PROXY_AUTHORIZATION_FILE)"
    );
    assert_eq!(configured_in(None, None, &env(&[(COMMAND_VARIABLE, "  "), ("HTTPS_PROXY", "http://p:3128")])), Ok(None));
    assert_eq!(
        configured_in(Some(" mint "), None, &env(&[(COMMAND_VARIABLE, "other"), ("ALL_PROXY", "http://a:1"), ("https_proxy", "http://p:3128")])),
        Ok(Some(Configured { source: Source::Command("mint".into()), upstream: "http://p:3128".into() }))
    );
    assert_eq!(
        configured_in(None, Some("/run/../run/token"), &env(&[("HTTP_PROXY", "https://p:443")])),
        Ok(Some(Configured { source: Source::File("/run/token".into()), upstream: "https://p:443".into() }))
    );
    assert_eq!(
        configured_in(Some("mint"), None, &env(&[("ALL_PROXY", "http://a:1")])).unwrap_err(),
        "--proxy-authorization-command / --proxy-authorization-file require HTTPS_PROXY (or HTTP_PROXY) to be set to the upstream proxy URL that the Proxy-Authorization value is for (ALL_PROXY alone is not consulted)"
    );
    assert_eq!(
        configured_in(Some("mint"), None, &env(&[("HTTPS_PROXY", "socks5://p:1080")])).unwrap_err(),
        "--proxy-authorization-command / --proxy-authorization-file support http:// and https:// upstream proxies only (check the scheme of HTTPS_PROXY / HTTP_PROXY)"
    );
    assert_eq!(header_value(" Bearer x \n"), Ok("Bearer x".into()));
    assert_eq!(header_value("a\r\nb").unwrap_err(), "proxy authorization value must be a single header line (control characters such as CR/LF are not allowed)");
    assert_eq!(header_value(&"x".repeat(16_385)).unwrap_err(), "proxy authorization value exceeds 16384 bytes");
}

#[test]
fn the_listener_takes_over_the_set_proxy_variables_for_the_runner_and_its_sessions() {
    let start: BTreeMap<&str, &str> = [("HTTPS_PROXY", "http://corp:3128"), ("http_proxy", ""), ("NO_PROXY", "internal")].into();
    let mut now: BTreeMap<String, String> = start.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
    let url = "http://runner:s@127.0.0.1:4000";
    let active = rewrite(url, &|name| start.get(name).map(|v| v.to_string()), &mut |name, value| {
        now.insert(name.into(), value.into());
    });
    assert_eq!(active.rewritten, vec!["HTTPS_PROXY"]);
    assert_eq!(now["HTTPS_PROXY"], url);
    assert_eq!(now["http_proxy"], "", "an empty variable is left alone");
    let original = original_env(Some(&active), now.clone().into_iter());
    assert_eq!(original["HTTPS_PROXY"], "http://corp:3128");
    let session: BTreeMap<&str, Option<String>> = session_env_for(&active, &|name| now.get(name).cloned()).into_iter().collect();
    assert_eq!(session["HTTPS_PROXY"].as_deref(), Some(url));
    for cleared in ["https_proxy", "http_proxy", "HTTP_PROXY", "ALL_PROXY", "all_proxy", "CLAUDE_CODE_ENABLE_PROXY_AUTH_HELPER", COMMAND_VARIABLE, FILE_VARIABLE] {
        assert_eq!(session[cleared], None, "{cleared}");
    }
    assert_eq!(session["NO_PROXY"].as_deref(), Some("internal"));
    assert_eq!(session["no_proxy"], None);
}

#[test]
fn a_session_through_the_operators_agent_proxy_is_refused_on_a_runner_with_the_listener() {
    let server = |pairs: &[(&str, &str)]| -> serde_json::Map<String, serde_json::Value> { pairs.iter().map(|(k, v)| (k.to_string(), serde_json::Value::from(*v))).collect() };
    let standalone = server(&[("CCR_AGENT_PROXY_RELAY_MODE", " agent_proxy_standalone ")]);
    let base = |env: Option<&'static serde_json::Map<String, serde_json::Value>>, url: Option<&str>| Standalone {
        session_id: "cse_1",
        server_env: env,
        runner_proxy_url: url.map(str::to_string),
        governed_git: false,
        git_config_armed: false,
        egress_listener: true,
    };
    let standalone: &'static _ = Box::leak(Box::new(standalone));
    assert_eq!(
        standalone_refusal(&base(Some(standalone), None)).unwrap(),
        "Session cse_1 routes through your self-hosted agent proxy, as the pool's relay mode asks, which this runner cannot combine with its --proxy-authorization-command / --proxy-authorization-file egress listener: the session would reach that proxy without the listener. Run this pool's sessions on a runner started with --agent-proxy-url / SELF_HOSTED_RUNNER_AGENT_PROXY_URL and without --proxy-authorization-command / --proxy-authorization-file, or change the pool's relay mode"
    );
    assert!(standalone_refusal(&base(Some(standalone), Some("https://p"))).unwrap().starts_with("Session cse_1 routes through the proxy that --agent-proxy-url / SELF_HOSTED_RUNNER_AGENT_PROXY_URL names,"));
    assert_eq!(standalone_refusal(&Standalone { egress_listener: false, ..base(Some(standalone), None) }), None);
    let hosted: &'static _ = Box::leak(Box::new(server(&[("CCR_AGENT_PROXY_RELAY_MODE", "selective")])));
    assert_eq!(standalone_refusal(&base(Some(hosted), None)), None);
    assert_eq!(
        standalone_refusal(&base(Some(hosted), Some("https://p"))).unwrap(),
        "Session cse_1: This environment sends sessions through Anthropic's relay, so a runner started with --agent-proxy-url / SELF_HOSTED_RUNNER_AGENT_PROXY_URL can't run it. Remove --agent-proxy-url / SELF_HOSTED_RUNNER_AGENT_PROXY_URL from this runner, or change the environment's relay mode"
    );
    let gateway_off: &'static _ = Box::leak(Box::new(server(&[("CCR_EGRESS_GATEWAY_ENABLED", "Off")])));
    assert!(standalone_refusal(&base(Some(gateway_off), Some("https://p"))).unwrap().contains("routes through the proxy that"));
    assert!(standalone_refusal(&base(None, Some("https://p"))).unwrap().contains("The server sent no session config to check the relay mode against"));
    let odd: &'static _ = Box::leak(Box::new(server(&[("CCR_AGENT_PROXY_RELAY_MODE", "sideways")])));
    assert!(standalone_refusal(&base(Some(odd), Some("https://p"))).unwrap().contains("names a relay mode this runner does not recognize"));
    assert!(standalone_refusal(&Standalone { governed_git: true, ..base(Some(standalone), None) }).unwrap().ends_with("without it, git would not trust the proxy's route to GitHub"));
}
