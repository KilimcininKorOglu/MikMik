use super::*;

use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{Receiver, RecvTimeoutError};

const CONVERSATION: &str = "5d4c3b2a-1f0e-4d9c-8b7a-6f5e4d3c2b1a";
const HELD: &str = "44444444-5555-4666-8777-888888888888";
const UNHELD: &str = "55555555-6666-4777-8888-999999999999";
const SESSION: &str = "ARTIFACT_YIELD_TEST_SESSION";

fn record(socket: &Path, conversation: &str, pid: u32) -> Value {
    json!({
        "pid": pid,
        "sessionId": conversation,
        "procStart": crate::platform::process_start(pid).unwrap_or_else(|| "unknown".to_string()),
        "kind": "interactive",
        "peerFeatures": ["notify_idle", FEATURE],
        "messagingSocketPath": socket.display().to_string(),
    })
}

fn env(own: &Path, conversation: &str, records: Vec<Value>) -> Env {
    Env {
        conversation: conversation.to_string(),
        own: Some(own.display().to_string()),
        records,
        alive: Box::new(|_| true),
        running: Box::new(|_| true),
        messaging: true,
        cwd: "/work/deck".to_string(),
    }
}

fn inbox(socket: &Path, env: Env) {
    let listener = std::os::unix::net::UnixListener::bind(socket).expect("bind the inbox");
    listener.set_nonblocking(true).expect("a nonblocking inbox");
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread().enable_io().build().unwrap();
        let listener = {
            let _entered = runtime.enter();
            tokio::net::UnixListener::from_std(listener).expect("the inbox listens")
        };
        while let Ok((stream, _)) = runtime.block_on(listener.accept()) {
            let pid = crate::platform::async_peer_pid(&stream);
            let Ok(stream) = stream.into_std() else { continue };
            let _ = stream.set_nonblocking(false);
            for line in std::io::BufReader::new(stream).lines().map_while(Result::ok) {
                let Ok(value) = serde_json::from_str::<Value>(&line) else { continue };
                if value.get("type").and_then(Value::as_str) == Some("control") {
                    control(&env, &value, pid);
                }
            }
        }
    });
}

struct Session {
    child: Child,
    stdin: ChildStdin,
    out: Receiver<String>,
    pid: u32,
}

impl Session {
    fn start(test: &str, socket: &Path, conversation: &str, wired: &[&str], records: Vec<Value>) -> Session {
        let path = module_path!().split_once("::").map_or(module_path!(), |(_, path)| path);
        let spec = json!({"socket": socket.display().to_string(), "conversation": conversation, "wired": wired, "records": records});
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", &format!("{path}::{test}"), "--nocapture", "--test-threads=1"])
            .env(SESSION, spec.to_string())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("start the other session");
        let stdin = child.stdin.take().expect("its stdin");
        let stdout = child.stdout.take().expect("its stdout");
        let (lines, out) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for line in std::io::BufReader::new(stdout).lines().map_while(Result::ok) {
                if lines.send(line).is_err() {
                    break;
                }
            }
        });
        let pid = child.id();
        let started = std::time::Instant::now();
        while !socket.exists() {
            assert!(started.elapsed() < Duration::from_secs(60), "the other session never bound its inbox");
            assert!(child.try_wait().is_ok_and(|status| status.is_none()), "the other session exited before binding its inbox");
            std::thread::sleep(Duration::from_millis(20));
        }
        Session { child, stdin, out, pid }
    }

    fn ask(&mut self, verb: &str, slug: &str) -> Value {
        writeln!(self.stdin, "{verb} {slug}").and_then(|()| self.stdin.flush()).expect("the other session reads");
        loop {
            match self.out.recv_timeout(Duration::from_secs(60)) {
                Ok(line) => {
                    if let Some((_, state)) = line.split_once("@@ ") {
                        return serde_json::from_str(state).expect("a state");
                    }
                }
                Err(RecvTimeoutError::Timeout) => panic!("the other session did not answer `{verb} {slug}`"),
                Err(RecvTimeoutError::Disconnected) => panic!("the other session exited"),
            }
        }
    }

    fn state(&mut self, slug: &str) -> Value {
        self.ask("state", slug)
    }

    fn until(&mut self, what: &str, slug: &str, done: impl Fn(&Value) -> bool) -> Value {
        let started = std::time::Instant::now();
        loop {
            let state = self.state(slug);
            if done(&state) {
                return state;
            }
            assert!(started.elapsed() < Duration::from_secs(10), "timed out waiting: {what}: {state}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn serve() -> bool {
    let Ok(spec) = crate::runtime_env::var(SESSION) else { return false };
    let spec: Value = serde_json::from_str(&spec).expect("a session spec");
    let socket = PathBuf::from(spec["socket"].as_str().expect("its socket"));
    for slug in spec["wired"].as_array().into_iter().flatten().filter_map(Value::as_str) {
        autoreact::wire(slug, &crate::tools::artifact::artifact_url(slug));
    }
    inbox(&socket, env(&socket, spec["conversation"].as_str().unwrap_or_default(), spec["records"].as_array().cloned().unwrap_or_default()));
    let mut notices: Vec<String> = Vec::new();
    for line in std::io::stdin().lock().lines().map_while(Result::ok) {
        let (verb, slug) = line.split_once(' ').unwrap_or((line.as_str(), ""));
        if verb == "forget" {
            forget_delivered(slug);
        }
        notices.extend(super::super::take_passive_notices());
        let state = json!({
            "enabled": autoreact::enabled(),
            "yielded": autoreact::yielded(slug),
            "paused": autoreact::paused(slug),
            "stopped_here": autoreact::stopped_here(slug),
            "row_state": autoreact::row_state(slug),
            "delivered": wire(|wire| wire.delivered.values().any(|delivered| delivered.slugs.contains(slug))),
            "notices": notices,
        });
        let mut out = std::io::stdout().lock();
        let _ = writeln!(out, "@@ {state}").and_then(|()| out.flush());
    }
    true
}

fn told(state: &Value, text: &str) -> bool {
    state["notices"].as_array().into_iter().flatten().filter_map(Value::as_str).any(|notice| notice.contains(text))
}

#[test]
fn a_session_that_resumes_the_conversation_takes_the_replies_another_session_holds() {
    if serve() {
        return;
    }
    let dir = PathBuf::from(format!("/tmp/ayt-{}-{}", std::process::id(), uuid::Uuid::new_v4().simple()));
    std::fs::create_dir_all(&dir).unwrap();
    let (taker, holder, stranger) = (dir.join("a.sock"), dir.join("b.sock"), dir.join("c.sock"));
    let own = record(&taker, CONVERSATION, std::process::id());
    let test = "a_session_that_resumes_the_conversation_takes_the_replies_another_session_holds";
    let mut holding = Session::start(test, &holder, CONVERSATION, &[HELD], vec![own.clone()]);
    let other = Session::start(test, &stranger, "another-conversation", &[], vec![own.clone()]);
    let records = vec![own, record(&holder, CONVERSATION, holding.pid)];
    inbox(&taker, env(&taker, CONVERSATION, records.clone()));
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
    let ask = |holders: &[Value]| {
        let holders = holders.to_vec();
        let taker_env = env(&taker, CONVERSATION, records.clone());
        runtime.block_on(async move {
            request(&taker_env, Ask { holders: &holders, holders_incomplete: false, slugs: vec![HELD.to_string(), UNHELD.to_string()], reason: "resume", already_replying: false, claim: None }).await
        })
    };

    let refused = ask(&[record(&stranger, CONVERSATION, other.pid)]);
    assert_eq!(refused.kind, "nothing_freed");
    assert!(refused.armable.is_empty());
    assert_eq!(holding.state(HELD)["yielded"], false, "the refusal handed nothing over");

    let gone = ask(&[record(&dir.join("gone.sock"), CONVERSATION, u32::MAX)]);
    assert_eq!(gone.kind, "nothing_freed", "a holder that cannot be reached frees nothing");

    let took = ask(&[record(&holder, CONVERSATION, holding.pid)]);
    assert_eq!(took.kind, "took_over");
    assert_eq!(took.armable, HashSet::from([HELD.to_string(), UNHELD.to_string()]), "one it held and one it did not hold are both this session's to arm");
    assert_eq!(took.yielded, HashSet::from([HELD.to_string()]));
    let handed = holding.state(HELD);
    assert!(handed["yielded"] == true && handed["paused"] == true && handed["stopped_here"] == true, "the holder's replies are paused, handed over: {handed}");
    assert_eq!(handed["row_state"], if handed["enabled"] == true { "yielded" } else { "none" });
    holding.until("the holder says the replies moved", HELD, |state| told(state, "Comment replies on 1 Artifact(s) moved to another session of this conversation"));

    took.undo(Some(&HashSet::from([HELD.to_string()])));
    let back = holding.until("the holder takes its replies back", HELD, |state| state["yielded"] == false);
    assert!(back["stopped_here"] == false && back["paused"] == false, "{back}");
    holding.until("the holder says they are back", HELD, |state| told(state, "Comment replies on 1 Artifact(s) are back with this session"));

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_publish_claims_the_replies_another_live_session_of_the_conversation_answers() {
    if serve() {
        return;
    }
    const CLAIMED: &str = "66666666-7777-4888-8999-000000000001";
    const UNCLAIMED: &str = "66666666-7777-4888-8999-000000000002";
    const LOST: &str = "66666666-7777-4888-8999-000000000003";
    let dir = PathBuf::from(format!("/tmp/ayc-{}-{}", std::process::id(), uuid::Uuid::new_v4().simple()));
    std::fs::create_dir_all(&dir).unwrap();
    let (publisher, holder) = (dir.join("a.sock"), dir.join("b.sock"));
    let own = record(&publisher, CONVERSATION, std::process::id());
    let mut holding = Session::start("a_publish_claims_the_replies_another_live_session_of_the_conversation_answers", &holder, CONVERSATION, &[CLAIMED], vec![own.clone()]);
    let records = vec![own, record(&holder, CONVERSATION, holding.pid)];
    inbox(&publisher, env(&publisher, CONVERSATION, records.clone()));
    let url = crate::tools::artifact::artifact_url(CLAIMED);
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
    let publisher_env = env(&publisher, CONVERSATION, records.clone());
    let others = [record(&holder, CONVERSATION, holding.pid)];
    let publish = |slug: &str, holders: &[Value], id: String| runtime.block_on(claim_with(&publisher_env, holders, false, slug, &crate::tools::artifact::artifact_url(slug), "\"Deck\"", id));

    let alone = claim(&[CLAIMED.to_string()], now_ms());
    assert!(publish(CLAIMED, &[], alone.clone()).is_none(), "no other live session: nothing to say");
    assert!(wire(|wire| !wire.claims.contains_key(&alone)), "the claim ended");

    let id = claim(&[CLAIMED.to_string()], now_ms());
    let took = publish(CLAIMED, &others, id.clone()).expect("a notice");
    assert!(took.starts_with("<task-notification>\n<task-type>artifact-watch-lifecycle</task-type>\n<summary>Another session of this conversation handed its replies on \"Deck\" to this one</summary>"), "{took}");
    assert!(
        took.contains(&format!("<event>Another live session of this same conversation was also armed to reply to comments on {url}; it paused its replies at this session's request, so only this session answers them now. Nothing to do; do not stop a watch on your own.</event>")),
        "{took}"
    );
    let handed = holding.state(CLAIMED);
    assert!(handed["yielded"] == true && handed["paused"] == true && handed["delivered"] == true, "the other session paused its replies and handed them over: {handed}");
    assert!(wire(|wire| !wire.claims.contains_key(&id)), "the claim ended");
    assert_eq!(holding.ask("forget", CLAIMED)["delivered"], false);

    let open = publish(UNCLAIMED, &others, claim(&[UNCLAIMED.to_string()], now_ms())).expect("a notice");
    assert!(open.contains("<summary>Another session of this conversation is open while replies are armed on \"Deck\"</summary>"), "{open}");
    assert!(open.contains("every comment will get a reply from both sessions until one stops. Tell the user; they can end either session's live-updates task in /tasks."), "{open}");

    let id = claim(&[LOST.to_string()], now_ms());
    wire(|wire| wire.claims.get_mut(&id).expect("claimed").lost.insert(LOST.to_string(), crate::peer::idle::own_address(&holder.display().to_string())));
    let lost = publish(LOST, &others, id).expect("a notice");
    assert!(lost.contains("<summary>This session handed its replies on \"Deck\" to another session of this conversation</summary>"), "{lost}");
    assert!(lost.contains("a publish the user asks for here takes them back; do not republish or stop a watch on your own."), "{lost}");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_holder_names_where_its_replies_went_and_when_they_come_back() {
    let urls: Vec<String> = ["a", "b", "c"].iter().map(|slug| format!("https://claude.ai/code/artifacts/{slug}")).collect();
    let moved = yielded_line(&urls[..1], "resume", &json!({"cwd": "/work/deck"}), 0);
    assert!(moved.starts_with("Automatic replies to comments on https://claude.ai/code/artifacts/a moved to the session that just resumed this conversation in "), "{moved}");
    assert!(moved.ends_with("; this session keeps watching for new versions only. To take them back here, publish the Artifact again or ask Claude to resume its replies."), "{moved}");
    let claimed = yielded_line(&urls, "claim", &json!({}), 0);
    assert!(claimed.starts_with("Automatic replies to comments on https://claude.ai/code/artifacts/a, https://claude.ai/code/artifacts/b and 1 more moved to another session of this conversation ("), "{claimed}");
    assert!(claimed.contains("), which just published or resumed them there; "), "{claimed}");
    assert_eq!(
        reverted_line(&urls[..1]),
        "Automatic replies to comments on https://claude.ai/code/artifacts/a are back in this session: the other session of this conversation did not keep them (it could not take them over, or it has since exited)."
    );
    assert_eq!(
        stopped_elsewhere_line(&urls[..2]),
        "Automatic replies to comments on https://claude.ai/code/artifacts/a, https://claude.ai/code/artifacts/b were stopped in the other session of this conversation, so they stay off here too. To turn them back on, publish the Artifact again or ask Claude to resume its replies."
    );
}
