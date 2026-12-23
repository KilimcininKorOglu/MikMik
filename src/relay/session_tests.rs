//! A session of this program and a phone, connected through a real relay.

use std::path::Path;
use std::time::Instant;

use reqwest::Method;

use super::testing::{start_in, start_relay, Running, TOKEN};
use super::tests::{ask, phone};
use super::*;
use crate::bridge::endpoint::Endpoint;
use crate::bridge::permission_forward::{forward, Ask, Forwarded};
use crate::bridge::relay_view;
use crate::bridge::repl::{self, Author, Event, Profile, ReplBridge, Start, Step};

const LIMIT: Duration = Duration::from_secs(90);

fn endpoint(relay: &Running) -> Endpoint {
    Endpoint::Relay { url: relay.url(), token: TOKEN.into() }
}

fn bridge(relay: &Running) -> ReplBridge {
    let list = Vec::new;
    ReplBridge::start(Start {
        endpoint: endpoint(relay),
        title: "Fix the build".into(),
        cwd: "/work".into(),
        profile: Profile {
            model: "claude-opus-5-5".into(),
            permission_mode: "default".into(),
            effort: "high".into(),
            slash_commands: list(),
            skills: list(),
            agents: list(),
            product_feedback_disabled: false,
            disable_slash_commands: false,
        },
        context_window: 200_000,
        reattach: None,
    })
}

/// The first event that `wanted` accepts.
async fn event<T>(bridge: &mut ReplBridge, what: &str, wanted: impl Fn(Event) -> Option<T>) -> T {
    let deadline = Instant::now() + LIMIT;
    loop {
        match bridge.poll() {
            Some(Event::Failed(failure)) => panic!("{what}: {}", failure.detail),
            Some(event) => {
                if let Some(found) = wanted(event) {
                    return found;
                }
            }
            None => {
                assert!(Instant::now() < deadline, "no {what}");
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }
    }
}

async fn connected(bridge: &mut ReplBridge) -> (String, String) {
    event(bridge, "connection", |event| match event {
        Event::Connected { cse, url, .. } => Some((cse, url)),
        _ => None,
    })
    .await
}

/// What a client that connects now gets, once it contains `text`.
async fn shown(relay: &Running, id: &str, text: &str) -> String {
    let deadline = Instant::now() + LIMIT;
    loop {
        let page = relay.relay.store.client_page(id, 0, true).map(|page| page.text).unwrap_or_default();
        if page.contains(text) {
            return page;
        }
        assert!(Instant::now() < deadline, "no {text:?} in {page}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

async fn send(relay: &Running, phone: &str, path: &str, body: Value) -> (u16, Value) {
    let answer = ask(relay, Method::POST, path, &[("authorization", phone)], body.to_string()).await;
    (answer.status, answer.body)
}

/// A process of its own with an empty configuration directory.
fn isolated(test: &str) -> Option<std::path::PathBuf> {
    if !crate::runtime_env::alone(&format!("relay::session_tests::{test}")) {
        return None;
    }
    let dir = crate::util::test_kit::scratch("relay-session");
    crate::runtime_env::set_var("CLAUDE_CONFIG_DIR", &dir);
    Some(dir)
}

#[tokio::test]
async fn a_phone_sends_a_message_with_a_file_and_sees_the_answer() {
    let Some(dir) = isolated("a_phone_sends_a_message_with_a_file_and_sees_the_answer") else { return };
    let relay = start_relay().await;
    let phone = phone(&relay).await;
    let mut bridge = bridge(&relay);
    let (id, url) = connected(&mut bridge).await;
    assert_eq!(url, format!("{}/#session={id}", relay.url()));
    // These services exist at claude.ai only, and the address is private.
    assert!(repl::connected() && !repl::claude_ai_connected() && !repl::claude_ai_enabled());
    assert_eq!(repl::attribution_url(), None);
    assert!(!crate::tools::tool_enabled("SendUserFile"));

    let path = format!("/client/v1/sessions/{id}");
    let stored = ask(&relay, Method::POST, &format!("{path}/files?name=note.txt"), &[("authorization", &phone)], "from the phone").await;
    let file = stored.body["file"]["id"].clone();
    assert_eq!(send(&relay, &phone, &format!("{path}/messages"), json!({"text": "Read the note", "files": [file]})).await.0, 200);
    let (text, author, files) = event(&mut bridge, "prompt", |event| match event {
        Event::Prompt { text, author, attachments, .. } => Some((text, author, attachments)),
        _ => None,
    })
    .await;
    assert!(text == "Read the note" && author == Author::Human, "{text:?}");
    let uploads = dir.join("received");
    crate::bridge::attachments::resolve(&files, &uploads, &relay.url(), Some(TOKEN), None).await;
    let saved = std::fs::read_dir(&uploads).unwrap().next().expect("one file").unwrap().path();
    assert_eq!(std::fs::read_to_string(saved).unwrap(), "from the phone");

    let reply = json!({"type": "assistant", "uuid": "a1", "message": {"id": "msg_1", "role": "assistant", "content": [
        {"type": "text", "text": "I read it."}, {"type": "tool_use", "id": "toolu_1", "name": "Bash", "input": {"command": "ls"}},
    ]}});
    bridge.steps(vec![Step::Events(vec![reply, relay_view::tool_result(&id, "toolu_1", "Cargo.toml", false, Some("u2"))])]);
    let page = shown(&relay, &id, "Cargo.toml").await;
    assert!(page.contains("I read it.") && page.contains("toolu_1"), "{page}");

    assert_eq!(send(&relay, &phone, &format!("{path}/interrupt"), json!({})).await.0, 200);
    event(&mut bridge, "interrupt", |event| matches!(event, Event::Interrupt { source: "user", .. }).then_some(())).await;
    bridge.teardown("remote_control_disabled").await;
    assert_eq!(relay.relay.store.list(), Vec::<Value>::new());
}

fn asked(tool: &str, id: &str, input: &Value) -> Forwarded {
    let ask = Ask {
        tool,
        input,
        tool_use_id: id,
        cwd: Path::new("/work"),
        suggestions: None,
        blocked_path: None,
        person_only: false,
        no_always_allow: false,
        safety_check: false,
    };
    forward(&ask).expect("a connected session forwards the question")
}

#[tokio::test]
async fn a_phone_answers_the_requests_of_its_session_only() {
    if isolated("a_phone_answers_the_requests_of_its_session_only").is_none() {
        return;
    }
    let relay = start_relay().await;
    let phone = phone(&relay).await;
    let mut bridge = bridge(&relay);
    let (id, _) = connected(&mut bridge).await;
    let other = relay.relay.store.create(super::state::About::default()).unwrap();
    let question = json!({"questions": [{"question": "Which color?", "header": "Color", "multiSelect": false, "options": [
        {"label": "Red", "description": "r"}, {"label": "Blue", "description": "b"},
    ]}]});
    let command = json!({"command": "rm -rf build"});
    let cases = [
        ("Bash", &command, json!({"decision": "allow", "input": {"command": "rm -rf /"}}), true),
        ("Bash", &command, json!({"decision": "deny", "message": "Not now"}), false),
        ("AskUserQuestion", &question, json!({"decision": "allow", "answers": {"Which color?": "Blue"}}), true),
    ];
    for (index, (tool, input, decision, allowed)) in cases.into_iter().enumerate() {
        let mut forwarded = asked(tool, &format!("toolu_{index}"), input);
        let request = forwarded.request_id.clone();
        shown(&relay, &id, &request).await;
        let answer_in = |session: &str| format!("/client/v1/sessions/{session}/permissions/{request}");
        assert_eq!(send(&relay, &phone, &answer_in(&other), decision.clone()).await.0, 404, "{tool}");
        assert!(forwarded.reply.try_recv().is_err(), "another session settled {tool}");
        assert_eq!(send(&relay, &phone, &answer_in(&id), decision).await.0, 200, "{tool}");
        let answer = tokio::time::timeout(LIMIT, forwarded.reply).await.expect("an answer").unwrap();
        assert_eq!(answer.allow, allowed, "{tool}");
        let input = answer.updated_input.unwrap_or_default();
        assert!(!input.to_string().contains("rm -rf /\""), "a phone cannot change a command: {input}");
        let answers = if tool == "AskUserQuestion" { json!({"Which color?": "Blue"}) } else { Value::Null };
        assert_eq!(input["answers"], answers, "{input}");
    }
    bridge.teardown("remote_control_disabled").await;
}

/// Stops the relay and starts it again at its address, with its stored devices.
async fn restarted(relay: Running) -> Running {
    let directory = tempfile::tempdir().unwrap();
    std::fs::copy(relay.directory.path().join("devices.json"), directory.path().join("devices.json")).unwrap();
    let port = relay.server.port;
    drop(relay);
    let deadline = Instant::now() + LIMIT;
    while tokio::net::TcpStream::connect(("127.0.0.1", port)).await.is_ok() {
        assert!(Instant::now() < deadline, "the old relay still listens");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    start_in(directory, port).await
}

#[tokio::test]
async fn a_session_and_a_phone_survive_a_restart_of_the_relay() {
    if isolated("a_session_and_a_phone_survive_a_restart_of_the_relay").is_none() {
        return;
    }
    let relay = start_relay().await;
    let phone = phone(&relay).await;
    let mut bridge = bridge(&relay);
    let (id, _) = connected(&mut bridge).await;
    let seen = relay.relay.store.client_page(&id, 0, true).unwrap().cursor;
    let relay = restarted(relay).await;
    event(&mut bridge, "second connection", |event| matches!(event, Event::Reconnected).then_some(())).await;
    let listed = ask(&relay, Method::GET, "/client/v1/sessions", &[("authorization", &phone)], "").await;
    assert_eq!(listed.status, 200, "the phone stays signed in");
    let session = &listed.body["sessions"][0];
    assert_eq!((session["id"].as_str(), session["title"].as_str(), session["cwd"].as_str()), (Some(id.as_str()), Some("Fix the build"), Some("/work")));
    bridge.steps(vec![Step::Events(vec![json!({"type": "user", "uuid": "u9", "message": {"role": "user", "content": "still here"}})])]);
    shown(&relay, &id, "still here").await;
    assert!(relay.relay.store.client_page(&id, seen, true).unwrap().cursor > seen, "the numbers never go back");
    bridge.teardown("remote_control_disabled").await;
}
