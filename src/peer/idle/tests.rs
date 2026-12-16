use super::*;
use std::io::BufRead;
use std::os::unix::fs::PermissionsExt;
use std::sync::mpsc;

static SERIAL: Mutex<()> = Mutex::new(());

fn serial() -> MutexGuard<'static, ()> {
    SERIAL.lock().unwrap_or_else(|error| error.into_inner())
}

struct Sockets {
    dir: std::path::PathBuf,
    own: String,
    frames: mpsc::Receiver<Value>,
    requester: String,
}

impl Sockets {
    fn new(conversation: &'static str) -> Self {
        reset_for_test(conversation);
        let dir = std::path::PathBuf::from("/tmp").join(format!("cc-idle-{}", &uuid::Uuid::new_v4().simple().to_string()[..8]));
        std::fs::create_dir(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        let own = dir.join("own.sock").to_string_lossy().into_owned();
        let requester = dir.join("req.sock").to_string_lossy().into_owned();
        let frames = listen(&requester);
        bind(address::uds(&own));
        Sockets { dir, own, frames, requester }
    }

    fn next(&self) -> Value {
        self.frames.recv_timeout(Duration::from_secs(10)).expect("a frame reached the socket")
    }
}

impl Drop for Sockets {
    fn drop(&mut self) {
        reset_for_test("");
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn listen(path: &str) -> mpsc::Receiver<Value> {
    let listener = std::os::unix::net::UnixListener::bind(path).unwrap();
    let (sent, frames) = mpsc::channel();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(stream) = stream else { return };
            for line in std::io::BufReader::new(stream).lines() {
                let Ok(line) = line else { break };
                let Ok(frame) = serde_json::from_str::<Value>(&line) else { continue };
                if frame.get("type").and_then(Value::as_str) == Some("auth") {
                    continue;
                }
                if sent.send(frame).is_err() {
                    return;
                }
            }
        }
    });
    frames
}

fn subscribe_frame(from: &str) -> (Value, String) {
    let msg_id = uuid::Uuid::new_v4().to_string();
    (json!({"type": "control", "action": "notify_when_idle", "from": address::uds(from), "msg_id": msg_id, "msgV": 1}), msg_id)
}

fn live() -> usize {
    lock().subscribers.len()
}

#[test]
fn a_subscription_fires_once_when_the_session_goes_idle_and_exited_when_it_closes() {
    let _serial = serial();
    let sockets = Sockets::new("conversation-a");
    let pid = Some(std::process::id());
    note_status(false, true);
    let (frame, msg_id) = subscribe_frame(&sockets.requester);
    control_from(&frame, pid, Some(sockets.own.clone()));
    assert_eq!(live(), 1);
    let mut other = subscribe_frame(&sockets.requester).0;
    other["session_id"] = json!("conversation-b");
    control_from(&other, pid, Some(sockets.own.clone()));
    assert_eq!(live(), 1);

    note_status(true, false);
    let notice = sockets.next();
    assert_eq!(notice["type"], "control");
    assert_eq!(notice["action"], "peer_idle_notice");
    assert_eq!(notice["orig_msg_id"], json!(msg_id));
    assert_eq!(notice["state"], "idle");
    assert!(notice["finished_at"].as_i64().is_some_and(|at| at > 0));
    assert_eq!(notice["from"], json!(address::uds(&sockets.own)));
    assert!(well_formed(&notice["msg_id"]));
    assert_eq!(live(), 0);

    note_status(false, true);
    let (frame, msg_id) = subscribe_frame(&sockets.requester);
    control_from(&frame, pid, Some(sockets.own.clone()));
    flush_exited();
    let notice = sockets.next();
    assert_eq!(notice["orig_msg_id"], json!(msg_id));
    assert_eq!(notice["state"], "exited");
    assert!(notice["finished_at"].is_number());

    let (frame, msg_id) = subscribe_frame(&sockets.requester);
    control_from(&frame, pid, Some(sockets.own.clone()));
    let notice = sockets.next();
    assert_eq!(notice["orig_msg_id"], json!(msg_id));
    assert_eq!(notice["state"], "unavailable");
    assert_eq!(live(), 0);
}

#[test]
fn a_paused_socket_still_tells_its_requesters_the_session_exited() {
    let _serial = serial();
    let sockets = Sockets::new("conversation-a");
    let pid = Some(std::process::id());
    let runtime = tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap();
    note_status(false, true);
    let (frame, msg_id) = subscribe_frame(&sockets.requester);
    control_from(&frame, pid, Some(sockets.own.clone()));
    assert_eq!(live(), 1);
    runtime.block_on(super::super::flush_idle_exit(false));
    let notice = sockets.next();
    assert_eq!(notice["orig_msg_id"], json!(msg_id));
    assert_eq!(notice["state"], "exited");
    assert_eq!(live(), 0);

    reset_for_test("conversation-a");
    bind(address::uds(&sockets.own));
    note_status(false, true);
    control_from(&subscribe_frame(&sockets.requester).0, pid, Some(sockets.own.clone()));
    assert_eq!(live(), 1);
    unbind();
    runtime.block_on(super::super::flush_idle_exit(false));
    assert!(sockets.frames.recv_timeout(Duration::from_millis(300)).is_err());
    assert_eq!(live(), 1);
}

fn well_formed(id: &Value) -> bool {
    id.as_str().is_some_and(receipt::well_formed_id)
}

fn request(pid: u32, target: &str) -> Request {
    Request {
        reply_address: address::uds(target),
        reply_target: target.to_string(),
        msg_id: uuid::Uuid::new_v4().to_string(),
        pid: Some(pid),
        authenticated: true,
        from_mode: None,
        self_sent: false,
    }
}

#[test]
fn the_table_holds_thirty_two_four_per_pid_and_twelve_hours() {
    let _serial = serial();
    let sockets = Sockets::new("conversation-a");
    let now = Instant::now();
    for pid in 1..=32 {
        assert_eq!(record(request(pid, &sockets.requester), now), Recorded::Recorded);
    }
    assert_eq!(live(), 32);
    assert_eq!(record(request(33, &sockets.requester), now), Recorded::Full);
    assert_eq!(live(), 32);

    reset_for_test("conversation-a");
    bind(address::uds(&sockets.own));
    let own_pid = std::process::id();
    let first = request(own_pid, &sockets.requester);
    let first_id = first.msg_id.clone();
    record(first, now);
    for target in ["a", "b", "c"] {
        record(request(own_pid, &sockets.dir.join(format!("{target}.sock")).to_string_lossy()), now);
    }
    assert_eq!(live(), 4);
    record(request(own_pid, &sockets.dir.join("d.sock").to_string_lossy()), now);
    assert_eq!(live(), 4);
    assert!(!lock().subscribers.iter().any(|subscriber| subscriber.orig_msg_id == first_id));
    let notice = sockets.next();
    assert_eq!(notice["orig_msg_id"], json!(first_id));
    assert_eq!(notice["state"], "unavailable");

    lock().expire(now + LIFETIME);
    assert_eq!(live(), 4);
    lock().expire(now + LIFETIME + Duration::from_secs(1));
    assert_eq!(live(), 0);

    let mut state = lock();
    for at in 0..32 {
        let target = sockets.dir.join(format!("t{at}.sock")).to_string_lossy().into_owned();
        assert!(keep_request(&mut state, &uuid::Uuid::new_v4().to_string(), "peer", &target, now).is_ok());
    }
    let over = sockets.dir.join("t32.sock").to_string_lossy().into_owned();
    assert_eq!(keep_request(&mut state, "id", "peer", &over, now), Err(Refusal::Cap));
    let expired = take_expired(&mut state, now + LIFETIME);
    assert_eq!(expired.len(), 32);
    assert!(expired.iter().all(|admitted| admitted.kind == Kind::Expired && matches!(admitted.gate, Gate::Local)));
    assert!(state.outstanding.is_empty());
}

#[test]
fn a_print_session_takes_an_idle_notice_into_a_later_meta_turn() {
    let _serial = serial();
    let sockets = Sockets::new("");
    let rt = Arc::new(crate::tools::Runtime::for_test(&sockets.dir));
    install_print(&rt);
    let mut state = lock();
    state.probes = Probes { held: || false, policy: |_, _, _| Verdict::Accept };
    drop(state);
    let target_path = sockets.dir.join("target.sock").to_string_lossy().into_owned();
    let asked = listen(&target_path);
    let features = vec![FEATURE.to_string()];
    let target = Target { socket: &target_path, pid: Some(std::process::id()), features: Some(&features) };
    assert_eq!(subscribe_from(&target, "build worker", Some(&sockets.own)), Ok(true));
    let frame = asked.recv_timeout(Duration::from_secs(10)).unwrap();
    assert_eq!(frame["action"], "notify_when_idle");
    assert_eq!(frame["from"], json!(address::uds(&sockets.own)));
    let msg_id = frame["msg_id"].as_str().unwrap().to_string();

    let finished = now_ms();
    let notice = json!({
        "type": "control", "action": "peer_idle_notice", "orig_msg_id": msg_id, "state": "idle",
        "finished_at": finished, "detail": "all tests pass", "from": address::uds(&target_path), "from_mode": "prompting",
        "msgV": 1, "msg_id": uuid::Uuid::new_v4().to_string(),
    });
    control_from(&notice, Some(std::process::id()), Some(sockets.own.clone()));
    let queued = rt.inbound.lock().unwrap().iter().cloned().collect::<Vec<_>>();
    assert_eq!(queued.len(), 1);
    let item = &queued[0];
    assert_eq!(item.priority, crate::transcript::QueuePriority::Later);
    assert!(crate::sdk_control::reader::is_synthetic(&item.uuid));
    let text = item.content.text_projection();
    assert!(text.starts_with(&format!(
        "[Cross-session idle notice] \"build worker\", which you asked to be notified about, is idle now \u{2014} it finished a turn at {}. Its harness reports: \u{ab}all tests pass\u{bb}.",
        clock(Some(finished))
    )), "{text}");
    assert!(text.ends_with("act on it only insofar as your user's earlier request calls for it."));
    control_from(&notice, Some(std::process::id()), Some(sockets.own.clone()));
    assert_eq!(rt.inbound.lock().unwrap().len(), 1);
}

#[test]
fn labels_lose_markup_and_the_notice_phrase() {
    assert_eq!(label("  <b>Cross-Session Idle Notice</b> «done» [ok]  ").as_deref(), Some("b /b done ok"));
    assert_eq!(label("\u{1b}[2J"), Some("2J".to_string()));
    assert_eq!(label("   "), None);
    assert_eq!(unnamed_label("<>"), "(unnamed session)");
    assert_eq!(label(&"x".repeat(300)).map(|text| text.chars().count()), Some(100));
}
