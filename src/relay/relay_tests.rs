use super::testing::{start_relay, Running, TOKEN};
use super::*;
use reqwest::Method;

pub(super) struct Answered {
    pub status: u16,
    pub cookie: Option<String>,
    pub body: Value,
}

/// One request: the headers are given as they are, so a test can leave out or
/// fake each of them.
pub(super) async fn ask(relay: &Running, method: Method, path: &str, headers: &[(&str, &str)], body: impl Into<reqwest::Body>) -> Answered {
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let mut request = client.request(method, format!("{}{path}", relay.url())).body(body);
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    let response = request.send().await.unwrap();
    let status = response.status().as_u16();
    let cookie = response.headers().get("set-cookie").map(|value| value.to_str().unwrap().to_string());
    Answered { status, cookie, body: serde_json::from_slice(&response.bytes().await.unwrap()).unwrap_or(Value::Null) }
}

fn shared() -> String {
    format!("Bearer {TOKEN}")
}

pub(super) async fn phone(relay: &Running) -> String {
    let body = json!({"token": TOKEN, "kind": "ios", "name": "Phone"}).to_string();
    let answer = ask(relay, Method::POST, "/client/v1/login", &[], body).await;
    assert_eq!((answer.status, answer.cookie), (200, None));
    format!("Bearer {}", answer.body["token"].as_str().unwrap())
}

/// A connected session: its id and the credential of its worker.
async fn session(relay: &Running) -> (String, String) {
    let auth = shared();
    let headers = [("authorization", auth.as_str())];
    let created = ask(relay, Method::POST, "/v1/code/sessions", &headers, json!({"title": "Build"}).to_string()).await;
    let id = created.body["session"]["id"].as_str().unwrap().to_string();
    let attached = ask(relay, Method::POST, &format!("/v1/code/sessions/{id}/bridge"), &headers, "{}").await;
    (id, format!("Bearer {}", attached.body["worker_jwt"].as_str().unwrap()))
}

fn devices(relay: &Running) -> usize {
    relay.relay.devices.views("").len()
}

#[tokio::test]
async fn every_endpoint_refuses_a_caller_without_its_own_credential() {
    let relay = start_relay().await;
    let (id, worker) = session(&relay).await;
    let phone = phone(&relay).await;
    let shared = shared();
    let computer = [
        (Method::POST, "/v1/code/sessions".to_string()),
        (Method::POST, format!("/v1/code/sessions/{id}/bridge")),
        (Method::POST, format!("/v1/code/sessions/{id}/client/presence")),
        (Method::POST, format!("/v1/sessions/{id}/archive")),
        (Method::PATCH, format!("/v1/sessions/{id}")),
        (Method::GET, "/api/oauth/files/x/content".to_string()),
        (Method::POST, "/v1/relay/pairing".to_string()),
    ];
    let worker_calls = [
        (Method::GET, format!("/v1/code/sessions/{id}/worker")),
        (Method::PUT, format!("/v1/code/sessions/{id}/worker")),
        (Method::POST, format!("/v1/code/sessions/{id}/worker/events")),
        (Method::GET, format!("/v1/code/sessions/{id}/worker/events/stream")),
    ];
    let client_calls = [
        (Method::GET, "/client/v1/sessions".to_string()),
        (Method::GET, "/client/v1/devices".to_string()),
        (Method::DELETE, "/client/v1/devices/x".to_string()),
        (Method::GET, format!("/client/v1/sessions/{id}/events")),
        (Method::POST, format!("/client/v1/sessions/{id}/messages")),
        (Method::POST, format!("/client/v1/sessions/{id}/files")),
        (Method::POST, format!("/client/v1/sessions/{id}/permissions/r")),
        (Method::POST, format!("/client/v1/sessions/{id}/interrupt")),
    ];
    let wrong = |allowed: &str| -> Vec<String> {
        let all = ["", "Bearer ", "Bearer wrong", &shared, &worker, &phone];
        all.into_iter().filter(|value| *value != allowed).map(str::to_string).collect()
    };
    for (calls, allowed) in [(&computer[..], &shared), (&worker_calls[..], &worker), (&client_calls[..], &phone)] {
        for (method, path) in calls {
            for credential in wrong(allowed) {
                let answer = ask(&relay, method.clone(), path, &[("authorization", &credential)], "{}").await;
                assert_eq!(answer.status, 401, "{method} {path} {credential:?}");
            }
        }
    }
    assert_eq!((relay.relay.store.list().len(), devices(&relay)), (1, 1));
}

#[tokio::test]
async fn a_large_body_without_a_credential_is_refused_before_it_is_read() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let relay = start_relay().await;
    let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", relay.server.port)).await.unwrap();
    // The body never comes, so only an answer to the head alone can arrive.
    stream.write_all(b"POST /v1/code/sessions HTTP/1.1\r\nHost: a\r\nContent-Length: 30000000\r\n\r\n").await.unwrap();
    let mut start = [0; 12];
    tokio::time::timeout(Duration::from_secs(5), stream.read_exact(&mut start)).await.expect("the relay answers").unwrap();
    assert_eq!(&start, b"HTTP/1.1 401");
    let shared = shared();
    let answer = ask(&relay, Method::POST, "/v1/code/sessions", &[("authorization", &shared)], vec![b' '; 65 * 1024]).await;
    assert_eq!((answer.status, relay.relay.store.list().len()), (413, 0));
}

// The sign-in of a browser: its page never sees the credential, and a request
// from another site cannot use the cookie.
#[tokio::test]
async fn a_browser_signs_in_with_a_cookie_that_other_sites_cannot_use() {
    let relay = start_relay().await;
    let own = relay.url();
    let body = json!({"token": TOKEN, "kind": "web", "name": "Browser"}).to_string();
    let foreign = ask(&relay, Method::POST, "/client/v1/login", &[("origin", "https://evil.example")], body.clone()).await;
    assert_eq!((foreign.status, devices(&relay)), (403, 0));
    let answer = ask(&relay, Method::POST, "/client/v1/login", &[("origin", &own)], body).await;
    assert_eq!((answer.status, answer.body.get("token")), (200, None));
    let cookie = answer.cookie.unwrap();
    for flag in ["HttpOnly", "Secure", "SameSite=Strict", "Path=/"] {
        assert!(cookie.split("; ").any(|part| part == flag), "{flag}: {cookie}");
    }
    let cookie = cookie.split(';').next().unwrap();
    let (id, _) = session(&relay).await;
    let path = format!("/client/v1/sessions/{id}/messages");
    let message = json!({"text": "hi"}).to_string();
    for origin in [None, Some("https://evil.example"), Some("null")] {
        let mut headers = vec![("cookie", cookie)];
        headers.extend(origin.map(|origin| ("origin", origin)));
        assert_eq!(ask(&relay, Method::POST, &path, &headers, message.clone()).await.status, 403, "{origin:?}");
    }
    assert!(relay.relay.store.client_page(&id, 0, true).is_some_and(|page| !page.text.contains("event: message")));
    assert_eq!(ask(&relay, Method::POST, &path, &[("cookie", cookie), ("origin", &own)], message).await.status, 200);
}

#[tokio::test]
async fn a_pairing_code_signs_one_device_in() {
    let relay = start_relay().await;
    let shared = shared();
    let made = ask(&relay, Method::POST, "/v1/relay/pairing", &[("authorization", &shared)], "").await.body;
    assert_eq!(made["expires_in"], 300);
    let pair = |code: &str, kind: &str| json!({"code": code, "kind": kind, "name": "Phone"}).to_string();
    let code = made["code"].as_str().unwrap();
    for (body, status) in [(pair("wrong", "ios"), 401), (pair(code, "tv"), 400), ("{".to_string(), 400), ("[]".to_string(), 400)] {
        assert_eq!(ask(&relay, Method::POST, "/client/v1/pair", &[], body.clone()).await.status, status, "{body}");
    }
    assert_eq!(devices(&relay), 0);
    let answer = ask(&relay, Method::POST, "/client/v1/pair", &[], pair(code, "android")).await;
    let phone = format!("Bearer {}", answer.body["token"].as_str().unwrap());
    assert_eq!(ask(&relay, Method::GET, "/client/v1/sessions", &[("authorization", &phone)], "").await.status, 200);
    assert_eq!(ask(&relay, Method::POST, "/client/v1/pair", &[], pair(code, "ios")).await.status, 401);
    assert_eq!(devices(&relay), 1);
}

#[tokio::test]
async fn a_wrong_shared_token_signs_no_device_in() {
    let relay = start_relay().await;
    for token in ["", "wrong", &TOKEN[1..]] {
        let body = json!({"token": token, "kind": "web", "name": "x"}).to_string();
        let answer = ask(&relay, Method::POST, "/client/v1/login", &[], body).await;
        assert_eq!((answer.status, answer.cookie), (401, None), "{token:?}");
    }
    assert_eq!(devices(&relay), 0);
}

#[tokio::test]
async fn removing_a_device_ends_its_open_stream() {
    let relay = start_relay().await;
    let (id, _) = session(&relay).await;
    let (lost, kept) = (phone(&relay).await, phone(&relay).await);
    let url = format!("{}/client/v1/sessions/{id}/events", relay.url());
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let mut stream = client.get(url).header("authorization", &lost).send().await.unwrap();
    assert!(stream.chunk().await.unwrap().is_some());
    let lost_id = lost.trim_start_matches("Bearer ").split('.').next().unwrap();
    let path = format!("/client/v1/devices/{lost_id}");
    assert_eq!(ask(&relay, Method::DELETE, &path, &[("authorization", &kept)], "").await.status, 200);
    let end = async { while let Ok(Some(_)) = stream.chunk().await {} };
    tokio::time::timeout(Duration::from_secs(5), end).await.expect("the stream ends");
    assert_eq!(ask(&relay, Method::GET, "/client/v1/sessions", &[("authorization", &lost)], "").await.status, 401);
    assert_eq!(ask(&relay, Method::GET, "/client/v1/sessions", &[("authorization", &kept)], "").await.status, 200);
}

#[tokio::test]
async fn malformed_client_requests_are_refused_and_reach_no_session() {
    let relay = start_relay().await;
    let (id, _) = session(&relay).await;
    let phone = phone(&relay).await;
    let headers = [("authorization", phone.as_str())];
    let messages = format!("/client/v1/sessions/{id}/messages");
    let decide = format!("/client/v1/sessions/{id}/permissions/r");
    let files = format!("/client/v1/sessions/{id}/files?name=a");
    let unknown = "/client/v1/sessions/cse_unknown0/messages".to_string();
    for (path, body, status) in [
        (&messages, b"text".to_vec(), 400),
        (&messages, br#"{"text": "x", "id": "../1"}"#.to_vec(), 400),
        (&messages, br#"{"text": "x", "files": [1]}"#.to_vec(), 400),
        (&messages, br#"{"text": 5}"#.to_vec(), 400),
        (&decide, br#"{"decision": "always"}"#.to_vec(), 400),
        (&decide, br#"{"decision": "allow", "answers": "x"}"#.to_vec(), 400),
        (&decide, br#"{"decision": "allow"}"#.to_vec(), 404),
        (&files, vec![0; 5 * 1024 * 1024 + 1], 413),
        (&unknown, br#"{"text": "x"}"#.to_vec(), 404),
    ] {
        assert_eq!(ask(&relay, Method::POST, path, &headers, body).await.status, status, "{path}");
    }
    let page = relay.relay.store.client_page(&id, 0, true).unwrap().text;
    assert!(!page.contains("event: message"), "{page}");
}

#[tokio::test]
async fn the_page_runs_only_its_own_script() {
    let relay = start_relay().await;
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let page = client.get(relay.url()).send().await.unwrap();
    let header = |name: &str| page.headers().get(name).map(|value| value.to_str().unwrap().to_string()).unwrap_or_default();
    let policy = header("content-security-policy");
    for rule in ["default-src 'none'", "script-src 'self'", "frame-ancestors 'none'", "form-action 'none'"] {
        assert!(policy.contains(rule), "{policy}");
    }
    let tag = header("etag");
    let again = client.get(relay.url()).header("if-none-match", tag).send().await.unwrap();
    assert_eq!(again.status().as_u16(), 304);
    for path in ["/app.js", "/style.css", "/icon.svg"] {
        assert_eq!(ask(&relay, Method::GET, path, &[], "").await.status, 200, "{path}");
    }
    assert_eq!(ask(&relay, Method::GET, "/devices.json", &[], "").await.status, 404);
}

#[test]
fn the_settings_come_from_options_and_then_from_the_environment() {
    let env = |name: &str| match name {
        "MIKMIK_RELAY_PORT" => Some("9000".to_string()),
        "MIKMIK_RELAY_HOST" => Some("0.0.0.0".to_string()),
        "MIKMIK_RELAY_STATE_DIR" => Some("/tmp/relay".to_string()),
        _ => None,
    };
    let words = |words: &[&str]| words.iter().map(|word| word.to_string()).collect::<Vec<_>>();
    let read = settings(&words(&["--port", "8351", "--public-url=https://relay.example.com/"]), &env).unwrap();
    assert_eq!(read, Settings {
        host: "0.0.0.0".into(),
        port: 8351,
        public_url: Some("https://relay.example.com".into()),
        tls: None,
        state_dir: "/tmp/relay".into(),
    });
    for wrong in [&["--port", "no"][..], &["--port"], &["--token", "x"], &["--tls-cert", "a"], &["--public-url", "http://relay.example.com"]] {
        assert!(settings(&words(wrong), &env).is_err(), "{wrong:?}");
    }
    let none = |_: &str| None;
    let read = settings(&[], &none).unwrap();
    assert_eq!((read.host.as_str(), read.port), ("127.0.0.1", 8350));
    assert!(token(&none).is_err());
    assert!(token(&|_: &str| Some("a".repeat(31))).is_err());
    assert!(token(&|_: &str| Some(format!("{} {}", "a".repeat(20), "b".repeat(20)))).is_err());
    assert!(token(&|_: &str| Some("a".repeat(32))).is_ok());
}

// Everything in a session passes the relay, so an open network needs HTTPS.
#[test]
fn a_relay_address_needs_https_outside_this_computer() {
    for (given, read) in [
        ("https://relay.example.com", "https://relay.example.com"),
        (" https://relay.example.com:8443/ ", "https://relay.example.com:8443"),
        ("http://127.0.0.1:8350", "http://127.0.0.1:8350"),
        ("http://localhost:8350/", "http://localhost:8350"),
        ("http://[::1]:8350", "http://[::1]:8350"),
    ] {
        assert_eq!(base_url(given).as_deref(), Ok(read), "{given}");
    }
    for wrong in [
        "", "relay.example.com", "http://relay.example.com", "http://127.0.0.1.example.com", "ftp://relay.example.com",
        "https://user:pass@relay.example.com", "https://relay.example.com/path", "https://relay.example.com/?a=b", "https://relay.example.com/#a",
    ] {
        assert!(base_url(wrong).is_err(), "{wrong}");
    }
}
