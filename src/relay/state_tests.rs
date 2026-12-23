use super::*;

fn connected(store: &Store) -> String {
    let id = store.create(About { title: "Fix the build".into(), host: "laptop".into(), ..About::default() }).unwrap();
    store.attach(&id, About::default()).unwrap();
    id
}

fn events(text: &str) -> Vec<(String, Value)> {
    let field = |frame: &str, name: &str| frame.lines().find_map(|line| line.strip_prefix(name)).map(str::to_string);
    text.split("\n\n")
        .filter(|frame| !frame.is_empty())
        .map(|frame| (field(frame, "event: ").unwrap(), serde_json::from_str(&field(frame, "data: ").unwrap()).unwrap()))
        .collect()
}

fn fresh(store: &Store, id: &str) -> Vec<(String, Value)> {
    events(&store.client_page(id, 0, true).unwrap().text)
}

/// The texts that a client which connects now sees.
fn texts(store: &Store, id: &str) -> Vec<String> {
    let messages = fresh(store, id).into_iter().filter(|(kind, _)| kind == "message");
    messages.flat_map(|(_, message)| message["blocks"].as_array().unwrap().clone()).filter_map(|block| block["text"].as_str().map(str::to_string)).collect()
}

fn queued(store: &Store, id: &str) -> Vec<Value> {
    let worker = store.0.lock().sessions[id].worker.clone();
    events(&store.worker_page(id, &worker, 0).unwrap().text).into_iter().map(|(_, event)| event).collect()
}

fn send(store: &Store, id: &str, frames: Vec<Value>) {
    let events: Vec<Value> = frames.into_iter().map(|frame| json!({"payload": frame})).collect();
    store.take_events(id, &json!({"events": events})).unwrap();
}

fn user(uuid: &str, text: &str) -> Value {
    json!({"type": "user", "uuid": uuid, "message": {"role": "user", "content": text}})
}

fn reply(uuid: &str, message: &str, text: &str) -> Value {
    json!({"type": "assistant", "uuid": uuid, "message": {"id": message, "content": [{"type": "text", "text": text}]}})
}

fn historical(mut frame: Value) -> Value {
    frame["historical"] = json!(true);
    frame
}

fn say(id: &str, text: &str, files: &[&str]) -> Say {
    Say { id: id.into(), text: text.into(), files: files.iter().map(|file| file.to_string()).collect(), platform: "ios" }
}

fn ask(store: &Store, id: &str, request: &str, tool: &str, input: Value) {
    send(store, id, vec![json!({"type": "control_request", "request_id": request, "request": {
        "subtype": "can_use_tool", "tool_name": tool, "input": input,
        "permission_suggestions": [{"type": "addRules", "rules": [{"toolName": tool}], "behavior": "allow", "destination": "userSettings"}],
    }})]);
}

fn allow() -> Answer {
    Answer { allow: true, ..Answer::default() }
}

// The computer sends its history after each connection. The live messages have
// other ids than the stored rows, and a person can write one text twice.
#[test]
fn a_resent_history_adds_only_what_the_clients_have_not_seen() {
    let store = Store::default();
    let id = connected(&store);
    send(&store, &id, vec![historical(user("row-1", "old"))]);
    send(&store, &id, vec![user("live-1", "yes"), reply("live-2", "msg_1", "one"), user("live-3", "yes")]);
    assert_eq!(texts(&store, &id), ["old", "yes", "one", "yes"]);
    store.attach(&id, About::default()).unwrap();
    let rows = [user("row-1", "old"), user("row-2", "yes"), reply("row-3", "msg_1", "one"), user("row-4", "yes"), user("row-5", "yes")];
    send(&store, &id, rows.map(historical).into());
    assert_eq!(texts(&store, &id), ["old", "yes", "one", "yes", "yes"]);
}

#[test]
fn a_relay_that_restarted_takes_the_session_back_and_sends_everything_again() {
    let before = Store::default();
    let id = connected(&before);
    send(&before, &id, vec![user("1", "hello")]);
    let seen = before.client_page(&id, 0, true).unwrap().cursor;
    // The numbers follow the clock, and a real restart takes longer than this.
    std::thread::sleep(Duration::from_millis(50));
    let after = Store::default();
    assert_eq!(after.attach("../etc", About::default()).err().map(|refusal| refusal.status), Some(400));
    after.attach(&id, About { title: "Again".into(), ..About::default() }).unwrap();
    send(&after, &id, vec![historical(user("1", "hello"))]);
    let page = after.client_page(&id, seen, true).unwrap();
    assert!(page.cursor > seen, "the numbers never go back");
    let kinds: Vec<String> = events(&page.text).into_iter().map(|(kind, _)| kind).collect();
    assert_eq!(kinds.first().map(String::as_str), Some("reset"));
    assert!(kinds.contains(&"message".to_string()), "{kinds:?}");
}

#[test]
fn a_client_continues_where_it_stopped_and_starts_over_when_it_missed_events() {
    let store = Store::default();
    let id = connected(&store);
    send(&store, &id, vec![user("1", "first")]);
    let cursor = store.client_page(&id, 0, true).unwrap().cursor;
    send(&store, &id, vec![user("2", "second")]);
    let next = events(&store.client_page(&id, cursor, true).unwrap().text);
    let messages: Vec<&Value> = next.iter().filter(|(kind, _)| kind == "message").map(|(_, data)| data).collect();
    assert_eq!((messages.len(), messages[0]["id"].as_str()), (1, Some("2")));
    assert!(next.iter().all(|(kind, _)| kind != "reset"), "{next:?}");
    send(&store, &id, (0..MAX_EVENTS + 5).map(|index| user(&format!("n{index}"), &format!("text {index}"))).collect());
    for first in [true, false] {
        let page = store.client_page(&id, cursor, first).unwrap();
        assert_eq!(events(&page.text)[0].0, "reset");
    }
    assert!(store.0.lock().sessions[&id].log.events.len() <= MAX_EVENTS);
}

#[test]
fn a_cleared_conversation_disappears_from_the_clients() {
    let store = Store::default();
    let id = connected(&store);
    send(&store, &id, vec![user("1", "secret")]);
    ask(&store, &id, "r1", "Bash", json!({"command": "ls"}));
    let cursor = store.client_page(&id, 0, true).unwrap().cursor;
    send(&store, &id, vec![json!({"type": "conversation_reset"}), user("2", "secret")]);
    let next = events(&store.client_page(&id, cursor, false).unwrap().text);
    assert_eq!(next[0].0, "reset");
    assert_eq!(texts(&store, &id), ["secret"], "the new conversation can hold the same text");
    assert_eq!(store.decide(&id, "r1", allow()).unwrap_err().status, 404);
}

// A phone repeats a request whose answer it lost, and the computer echoes the
// message with the id that the phone gave it.
#[test]
fn a_repeated_message_arrives_and_shows_once() {
    let store = Store::default();
    let id = connected(&store);
    for _ in 0..2 {
        store.say(&id, say("0b7c", "run the tests", &[])).unwrap();
    }
    send(&store, &id, vec![user("0B7C", "run the tests")]);
    assert_eq!(texts(&store, &id), ["run the tests"]);
    let waiting = queued(&store, &id);
    assert_eq!(waiting.len(), 1);
    assert_eq!(waiting[0]["payload"], json!({
        "type": "user", "message": {"role": "user", "content": "run the tests"}, "parent_tool_use_id": null,
        "session_id": id, "uuid": "0b7c", "client_platform": "ios",
    }));
    store.delivered(&id, &json!({"updates": [{"event_id": waiting[0]["event_id"], "status": "received"}]})).unwrap();
    assert_eq!(queued(&store, &id), Vec::<Value>::new());
}

#[test]
fn a_refused_message_changes_nothing() {
    let store = Store::default();
    let (id, other) = (connected(&store), connected(&store));
    let file = |session: &str, size: usize| store.add_file(session, "a.txt", vec![b'a'; size]).unwrap()["id"].as_str().unwrap().to_string();
    let foreign = file(&other, 1);
    let (half, rest) = (file(&id, MAX_MESSAGE_BYTES / 2 + 1), file(&id, MAX_MESSAGE_BYTES / 2 + 1));
    let many: Vec<&str> = vec![half.as_str(); MAX_MESSAGE_FILES + 1];
    let long = "a".repeat(TEXT_LIMIT + 1);
    for (text, files, status) in [
        ("  ", vec![], 400),
        (long.as_str(), vec![], 413),
        ("x", vec![foreign.as_str()], 404),
        ("x", vec!["unknown"], 404),
        ("x", vec![half.as_str(), half.as_str()], 404),
        ("x", vec![half.as_str(), rest.as_str()], 413),
        ("x", many, 400),
    ] {
        assert_eq!(store.say(&id, say("m", text, &files)).unwrap_err().status, status, "{files:?}");
    }
    assert_eq!(store.say("cse_unknown0", say("m", "x", &[])).unwrap_err().status, 404);
    assert_eq!((texts(&store, &id), queued(&store, &id)), (vec![], vec![]));
    assert!(store.take_file(&half).is_none(), "a file that no message sent is not given out");
    store.say(&id, say("m", "", &[&half])).unwrap();
    assert_eq!(store.take_file(&half).unwrap().len(), MAX_MESSAGE_BYTES / 2 + 1);
}

#[test]
fn a_full_queue_refuses_a_message_and_keeps_the_waiting_ones() {
    let store = Store::default();
    let id = connected(&store);
    for index in 0..MAX_QUEUED {
        store.say(&id, say(&format!("m{index}"), "x", &[])).unwrap();
    }
    assert_eq!(store.say(&id, say("late", "late", &[])).unwrap_err().status, 429);
    assert_eq!(queued(&store, &id).len(), MAX_QUEUED);
    assert!(!texts(&store, &id).contains(&"late".to_string()));
}

// The session shows an image to the model only when it has no digest.
#[test]
fn an_image_is_recognized_by_its_bytes_and_not_by_its_name() {
    let store = Store::default();
    let id = connected(&store);
    let add = |name: &str, bytes: &[u8]| store.add_file(&id, name, bytes.to_vec()).unwrap()["id"].as_str().unwrap().to_string();
    let files = [add("photo.txt", b"\x89PNG\r\n\x1a\nrest"), add("note.png", b"abc")];
    store.say(&id, say("m", "look", &[&files[0], &files[1]])).unwrap();
    let sent = &queued(&store, &id)[0]["payload"]["file_attachments"];
    assert_eq!((sent[0]["is_image"].as_bool(), sent[0].get("sha256")), (Some(true), None));
    assert_eq!(sent[1]["is_image"], false);
    // SHA-256 of "abc", from FIPS 180-2.
    assert_eq!(sent[1]["sha256"], "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
    assert_eq!((sent[0]["position"].as_u64(), sent[1]["position"].as_u64()), (Some(1), Some(2)));
}

#[test]
fn an_answer_takes_the_tool_and_the_input_from_the_waiting_request() {
    let store = Store::default();
    let id = connected(&store);
    ask(&store, &id, "r1", "Bash", json!({"command": "rm x"}));
    store.decide(&id, "r1", Answer { allow: true, for_session: true, ..Answer::default() }).unwrap();
    ask(&store, &id, "r2", "Bash", json!({"command": "rm y"}));
    store.decide(&id, "r2", Answer { message: Some("use trash".into()), ..Answer::default() }).unwrap();
    let sent: Vec<Value> = queued(&store, &id).into_iter().map(|event| event["payload"]["response"].clone()).collect();
    assert_eq!(sent, [
        json!({"subtype": "success", "request_id": "r1", "response": {"behavior": "allow", "toolName": "Bash", "updatedPermissions": [
            {"type": "addRules", "rules": [{"toolName": "Bash"}], "behavior": "allow", "destination": "session"},
        ]}}),
        json!({"subtype": "success", "request_id": "r2", "response": {"behavior": "deny", "message": "use trash", "toolName": "Bash"}}),
    ]);
    assert!(fresh(&store, &id).iter().any(|(kind, data)| kind == "approval_closed" && data["request_id"] == "r1"));
    assert_eq!(store.decide(&id, "r1", allow()).unwrap_err().status, 404, "a request takes one answer");
}

#[test]
fn a_question_takes_one_answer_for_each_question() {
    let store = Store::default();
    let id = connected(&store);
    let input = json!({"questions": [{"question": "Which one?", "options": []}, {"question": "How many?", "multiSelect": true, "options": []}]});
    ask(&store, &id, "q", "AskUserQuestion", input.clone());
    let answer = |answers: Value| Answer { allow: true, answers: answers.as_object().cloned(), ..Answer::default() };
    for wrong in [
        Value::Null,
        json!({}),
        json!({"Which one?": "A"}),
        json!({"Which one?": "A", "How many?": []}),
        json!({"Which one?": "A", "How many?": 3}),
        json!({"Which one?": "A", "How many?": "1", "Other": "x"}),
    ] {
        assert_eq!(store.decide(&id, "q", answer(wrong.clone())).unwrap_err().status, 400, "{wrong}");
    }
    assert_eq!(queued(&store, &id), Vec::<Value>::new());
    store.decide(&id, "q", answer(json!({"Which one?": "A", "How many?": ["1", "2"]}))).unwrap();
    let mut expected = input;
    expected["answers"] = json!({"Which one?": "A", "How many?": "1, 2"});
    assert_eq!(queued(&store, &id)[0]["payload"]["response"]["response"]["updatedInput"], expected);
}

#[test]
fn a_refused_answer_leaves_the_request_waiting() {
    let store = Store::default();
    let (id, other) = (connected(&store), connected(&store));
    ask(&store, &id, "r1", "Bash", json!({"command": "rm x"}));
    ask(&store, &id, "plan", "ExitPlanMode", json!({"plan": "x"}));
    let changed = Answer { allow: true, answers: json!({"command": "rm -rf /"}).as_object().cloned(), ..Answer::default() };
    assert_eq!(store.decide(&id, "r1", changed).unwrap_err().status, 400);
    assert_eq!(store.decide(&id, "plan", Answer { allow: true, for_session: true, ..Answer::default() }).unwrap_err().status, 400);
    assert_eq!(store.decide(&other, "r1", allow()).unwrap_err().status, 404, "the request belongs to another session");
    assert_eq!((queued(&store, &id), queued(&store, &other)), (vec![], vec![]));
    let waiting: Vec<Value> = fresh(&store, &id).into_iter().filter(|(kind, _)| kind == "approval").map(|(_, data)| data["request_id"].clone()).collect();
    assert!(waiting.contains(&json!("r1")) && waiting.contains(&json!("plan")), "{waiting:?}");
}

#[test]
fn a_replaced_worker_is_told_so_and_an_unknown_one_is_refused() {
    let store = Store::default();
    let (id, other) = (connected(&store), connected(&store));
    let first = store.attach(&id, About::default()).unwrap();
    let second = store.attach(&id, About::default()).unwrap();
    assert!(second.epoch > first.epoch);
    let status = |id: &str, token: &str| store.check_worker(id, token).err().map(|refusal| refusal.status);
    assert_eq!(status(&id, &second.token), None);
    assert_eq!(status(&id, &first.token), Some(409));
    assert_eq!(status(&other, &second.token), Some(401));
    assert_eq!(status(&id, ""), Some(401));
    assert_eq!(status("cse_unknown0", &second.token), Some(401));
    assert!(store.worker_page(&id, &sha256(first.token.as_bytes()), 0).is_none(), "its stream ends");
    let created = store.create(About::default()).unwrap();
    assert_eq!(status(&created, ""), Some(401), "a session without a worker takes no token");
}

#[test]
fn a_silent_computer_is_offline_after_a_minute_and_forgotten_after_a_quarter_hour() {
    let store = Store::default();
    let id = connected(&store);
    let file = store.add_file(&id, "a", vec![1]).unwrap()["id"].as_str().unwrap().to_string();
    let now = Instant::now();
    let status = || store.list().first().map(|session| session["status"].as_str().unwrap().to_string());
    store.sweep(now + Duration::from_secs(50));
    assert_eq!(status().as_deref(), Some("idle"));
    store.sweep(now + Duration::from_secs(61));
    assert_eq!(status().as_deref(), Some("offline"));
    store.heard(&id).unwrap();
    assert_eq!(status().as_deref(), Some("idle"));
    store.put_worker(&id, &json!({"worker_status": "requires_action"})).unwrap();
    assert_eq!(status().as_deref(), Some("waiting"));
    store.put_worker(&id, &json!({"connection_status": "disconnected"})).unwrap();
    assert_eq!(status().as_deref(), Some("offline"));
    store.sweep(Instant::now() + Duration::from_secs(16 * 60));
    assert_eq!(status(), None);
    assert!(store.0.lock().files.iter().all(|kept| kept.id != file));
}

#[test]
fn the_number_of_sessions_and_the_stored_files_are_limited() {
    let store = Store::default();
    let id = connected(&store);
    for _ in 1..MAX_SESSIONS {
        connected(&store);
    }
    assert_eq!(store.create(About::default()).unwrap_err().status, 403);
    assert_eq!(store.attach("cse_another000", About::default()).err().map(|refusal| refusal.status), Some(403));
    assert_eq!(store.list().len(), MAX_SESSIONS);
    let block = vec![0; MAX_MESSAGE_BYTES];
    let kept = (0..20).filter(|_| store.add_file(&id, "a", block.clone()).is_ok()).count();
    assert_eq!(kept, MAX_STORED_BYTES / MAX_MESSAGE_BYTES);
    assert_eq!(store.add_file(&id, "a", Vec::new()).unwrap_err().status, 400);
}
