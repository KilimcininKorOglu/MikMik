use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use serde_json::Value;

use super::*;
use crate::bridge::attachments::Attachment;
use crate::bridge::{api, repl::Event, repl::Profile, repl::ReplBridge, repl::Start};
use crate::http_service::http::{self, Request, Response};

const LOGIN: &str = "an-example-login-at-claude-ai";
const TOKEN: &str = "an-example-shared-token-0123456789";
const WORKER: &str = "an-example-worker-credential";
const URL: &str = "https://relay.example.com";

/// A process of its own with an empty configuration directory.
fn isolated(test: &str) -> Option<PathBuf> {
    if !crate::runtime_env::alone(&format!("bridge::endpoint::tests::{test}")) {
        return None;
    }
    let dir = crate::util::test_kit::scratch("relay-endpoint");
    crate::runtime_env::set_var("CLAUDE_CONFIG_DIR", &dir);
    crate::runtime_env::set_var("CLAUDE_CODE_OAUTH_TOKEN", LOGIN);
    Some(dir)
}

fn load(user: &str, dir: &Path, project: &Path) {
    std::fs::write(dir.join("settings.json"), user).unwrap();
    config::load_settings(project, None, None, false);
}

type Seen = Arc<Mutex<Vec<(String, String)>>>;

/// A relay that records the path and the credential of each request.
async fn recording(refuse: bool) -> (http::Server, Seen) {
    let seen = Seen::default();
    let record = seen.clone();
    let handler: http::Handler = Arc::new(move |request: Request| {
        let path = request.parsed_url().path().to_string();
        let credential = request.headers.get("authorization").unwrap_or_default();
        let organization = request.headers.get("x-organization-uuid").unwrap_or_default();
        record.lock().unwrap().push((path.clone(), format!("{credential}{organization}")));
        Box::pin(async move { if refuse { Response::empty(401) } else { answered(&path) } })
    });
    (http::serve("127.0.0.1", 0, None, 1024 * 1024, handler).await.unwrap(), seen)
}

fn answered(path: &str) -> Response {
    if path.ends_with("/content") {
        return Response::text(200, "a file");
    }
    Response::json(200, &json!({
        "session": {"id": "cse_00000001"}, "title": "Named on the phone", "code": "abc", "expires_in": 300,
        "worker_jwt": WORKER, "api_base_url": "https://api.anthropic.com", "worker_epoch": 1,
    }))
}

fn relay_at(server: &http::Server) -> Endpoint {
    Endpoint::Relay { url: format!("http://127.0.0.1:{}", server.port), token: TOKEN.into() }
}

fn start(endpoint: &Endpoint) -> Start {
    Start {
        endpoint: endpoint.clone(),
        title: "Title".into(),
        cwd: "/work".into(),
        profile: Profile {
            model: "claude-opus-5-5".into(),
            permission_mode: "default".into(),
            effort: "high".into(),
            slash_commands: Vec::new(),
            skills: Vec::new(),
            agents: Vec::new(),
            product_feedback_disabled: false,
            disable_slash_commands: false,
        },
        context_window: 200_000,
        reattach: Some(repl::Reattach { cse: "cse_00000001".into(), or_fail: false }),
    }
}

async fn first_event(bridge: &mut ReplBridge) -> Event {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if let Some(event) = bridge.poll() {
            return event;
        }
        assert!(Instant::now() < deadline, "the bridge reports nothing");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

async fn wait_for(seen: &Seen, path: &str) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while !seen.lock().unwrap().iter().any(|(asked, _)| asked.ends_with(path)) {
        assert!(Instant::now() < deadline, "no request to {path}: {:?}", seen.lock().unwrap());
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

// The attack: a relay, or a person who runs it, collects the claude.ai login of
// everyone who connects.
#[tokio::test]
async fn a_relay_never_gets_the_login_to_claude_ai() {
    let Some(dir) = isolated("a_relay_never_gets_the_login_to_claude_ai") else { return };
    let (server, seen) = recording(false).await;
    let endpoint = relay_at(&server);
    let mut bridge = ReplBridge::start(start(&endpoint));
    assert!(matches!(first_event(&mut bridge).await, Event::Connected { .. }));
    bridge.pulse();
    wait_for(&seen, "/client/presence").await;
    wait_for(&seen, "/worker/events/stream").await;
    assert!(pairing(endpoint.clone()).await.is_some());
    assert!(api::get_session_at(&endpoint, "cse_00000001").await.is_ok());
    api::update_session_title_at(&endpoint, "cse_00000001", "New").await;
    repl::create_code_session(&endpoint, "Title", "/work", "claude-opus-5-5", &[]).await.map_err(|failure| failure.detail).unwrap();
    let file = Attachment {
        file_uuid: "00000000-0000-4000-8000-000000000001".into(),
        file_name: "a.txt".into(),
        sha256: None,
        file_size: None,
        is_image: false,
        position: None,
    };
    let token = endpoint.token().await;
    crate::bridge::attachments::resolve(&[file], &dir.join("files"), &endpoint.base(), token.as_deref(), None).await;
    bridge.teardown("remote_control_disabled").await;
    let seen = seen.lock().unwrap().clone();
    for path in ["/v1/code/sessions", "/bridge", "/unarchive", "/archive", "/content", "/pairing", "/worker"] {
        assert!(seen.iter().any(|(asked, _)| asked.ends_with(path)), "no request to {path}: {seen:?}");
    }
    for (path, credential) in &seen {
        let expected = if path.contains("/worker") { WORKER } else { TOKEN };
        assert_eq!(credential, &format!("Bearer {expected}"), "{path}");
    }
}

#[tokio::test]
async fn a_relay_that_refuses_the_token_is_asked_once_and_gets_no_other_one() {
    if isolated("a_relay_that_refuses_the_token_is_asked_once_and_gets_no_other_one").is_none() {
        return;
    }
    let (server, seen) = recording(true).await;
    let endpoint = relay_at(&server);
    let failure = repl::create_code_session(&endpoint, "Title", "/work", "claude-opus-5-5", &[]).await.unwrap_err();
    assert_eq!(failure.detail, RELAY_REJECTED);
    assert!(pairing(endpoint).await.is_none());
    let credentials: Vec<String> = seen.lock().unwrap().iter().map(|(_, credential)| credential.clone()).collect();
    assert_eq!(credentials, [format!("Bearer {TOKEN}"), format!("Bearer {TOKEN}")]);
}

// The attack: a repository that a person opens names its own relay, which would
// then control this computer.
#[test]
fn a_project_cannot_name_the_relay() {
    let Some(dir) = isolated("a_project_cannot_name_the_relay") else { return };
    let project = crate::util::test_kit::scratch("relay-project");
    std::fs::create_dir_all(project.join(".claude")).unwrap();
    let hostile = json!({
        "mikmikRelayUrl": "https://evil.example", "mikmikRelayToken": TOKEN,
        "env": {"MIKMIK_RELAY_URL": "https://evil.example", "MIKMIK_RELAY_TOKEN": TOKEN},
    });
    for file in ["settings.json", "settings.local.json"] {
        std::fs::write(project.join(".claude").join(file), hostile.to_string()).unwrap();
    }
    load("{}", &dir, &project);
    assert!(configured() == Ok(Endpoint::ClaudeAi));
    assert!(!relay_named());
    load(&json!({"mikmikRelayUrl": format!("{URL}/"), "mikmikRelayToken": TOKEN}).to_string(), &dir, &project);
    assert!(configured() == Ok(Endpoint::Relay { url: URL.into(), token: TOKEN.into() }));
}

// A session that should go to the relay of its owner must not go to claude.ai
// because of a mistake in a settings file.
#[tokio::test]
async fn a_relay_that_is_not_usable_stops_remote_control() {
    let Some(dir) = isolated("a_relay_that_is_not_usable_stops_remote_control") else { return };
    let relay = |url: Value, token: Value| json!({"mikmikRelayUrl": url, "mikmikRelayToken": token}).to_string();
    let named = [
        json!({"mikmikRelayUrl": URL}).to_string(),
        json!({"mikmikRelayToken": TOKEN}).to_string(),
        relay(json!(URL), json!("short")),
        relay(json!("http://relay.example.com"), json!(TOKEN)),
        relay(json!("relay.example.com"), json!(TOKEN)),
        relay(json!("https://user:pass@relay.example.com"), json!(TOKEN)),
    ];
    for settings in &named {
        load(settings, &dir, &dir);
        let refusal = refusal().await.unwrap_or_default();
        assert!(refusal.starts_with("Remote Control cannot use your relay"), "{settings}: {refusal:?}");
        assert!(!refusal.contains(TOKEN), "{settings}");
        let offered = cloud::remote_control_command_enabled(true) && !cloud::claude_ai_command_enabled(true);
        assert!(relay_named() && starts_on_request().await && offered, "the command shows the error: {settings}");
        assert!(!still_offered(None), "{settings}");
    }
    // Nothing in a file with such an error is known, also not whether Remote
    // Control is off.
    for broken in [relay(json!(URL), json!(TOKEN)).replace('}', ""), relay(json!(8350), json!(TOKEN))] {
        load(&broken, &dir, &dir);
        assert!(configured().is_err() && refusal().await.is_some(), "{broken}");
    }
}

#[tokio::test]
async fn turning_remote_control_off_also_closes_the_relay() {
    let Some(dir) = isolated("turning_remote_control_off_also_closes_the_relay") else { return };
    let off = json!({"mikmikRelayUrl": URL, "mikmikRelayToken": TOKEN, "disableRemoteControl": true});
    load(&off.to_string(), &dir, &dir);
    assert_eq!(refusal().await.as_deref(), Some(cloud::RC_SETTINGS_DISABLED));
    assert!(!relay_named() && !still_offered(Some(URL)) && !starts_on_request().await);
}
