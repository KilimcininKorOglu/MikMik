use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::sync::Mutex;

use super::super::{per_thread, state as scan_state, Seen};
use super::*;

const URL_BASE: &str = "https://claude.ai/code/artifact/";

static CALLS: LazyLock<Mutex<HashMap<String, Vec<(String, Value)>>>> = LazyLock::new(Mutex::default);

use std::sync::LazyLock;

fn watch_calls(slug: &str) {
    CALLS.lock().unwrap().insert(slug.to_string(), Vec::new());
}

fn calls(slug: &str) -> Vec<(String, Value)> {
    CALLS.lock().unwrap().get(slug).cloned().unwrap_or_default()
}

pub(super) fn fake_tool(_rt: &Runtime, id: &str, input: &Value) -> Option<Result<ToolOutput, String>> {
    let slug = input["url"].as_str().and_then(crate::tools::artifact::slug_of)?;
    let mut calls = CALLS.lock().unwrap();
    let made = calls.get_mut(&slug)?;
    let mut seen = input.clone();
    if let Some(path) = input["file_path"].as_str() {
        seen["content"] = json!(std::fs::read_to_string(path).unwrap_or_default());
    }
    made.push((id.to_string(), seen));
    let mut output = ToolOutput::ok("done");
    if input["action"] == "reply" {
        output.result = Some(json!({"replied": true, "thread_id": input["thread_id"], "comment_id": format!("c0ffee{:02}", made.len())}));
    } else {
        let staged = super::super::auto_edit(&slug, id);
        let (attribution, base) = staged.expect("the edit's publish carries its staged grant");
        made.last_mut().unwrap().1["attribution"] = json!({"grant": attribution, "base": base});
        super::super::auto_edit_published(&slug, id, "1765300001-abd");
        output.result = Some(json!({"url": input["url"], "path": input["file_path"], "version": "1765300001-abd"}));
    }
    Some(Ok(output))
}

fn fake_messages(answers: Vec<&'static str>) -> (u16, std::sync::mpsc::Receiver<Value>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let (seen, heard) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut answers = answers.into_iter();
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { return };
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut length = 0usize;
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                    break;
                }
                if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    length = value.trim().parse().unwrap_or(0);
                }
            }
            let mut body = vec![0u8; length];
            let _ = reader.read_exact(&mut body);
            let _ = seen.send(serde_json::from_slice(&body).unwrap_or(Value::Null));
            let text = answers.next().unwrap_or("");
            let reply = json!({"id": "msg_1", "type": "message", "role": "assistant", "model": "claude-haiku-5-5", "content": [{"type": "text", "text": text}], "stop_reason": "end_turn", "usage": {"input_tokens": 10, "output_tokens": 5}}).to_string();
            let _ = write!(stream, "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{reply}", reply.len());
        }
    });
    (port, heard)
}

fn runtime(port: u16) -> Arc<Runtime> {
    let dir = std::env::temp_dir().join(format!("artifact-autoreply-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let rt = Runtime { api: crate::api::ApiClient::feedback_test_client(format!("http://127.0.0.1:{port}")), ..Runtime::for_test(&dir) };
    {
        let mut policy = rt.policy.lock().unwrap();
        policy.mode = crate::permissions::Mode::BypassPermissions;
        policy.interactive = true;
    }
    Arc::new(rt)
}

fn ago(ms: i64) -> String {
    (chrono::Utc::now() - chrono::Duration::milliseconds(ms)).to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

fn human(id: &str, text: &str) -> Value {
    json!({"id": id, "account": "acct", "text": text, "createdAt": ago(20_000), "sentByViewer": false, "toClaudeAt": ago(10_000)})
}

fn thread(id: &str, edit_capable: bool, comments: Vec<Value>) -> Value {
    json!({"id": id, "resolved": false, "claudeActivated": true, "editCapable": edit_capable, "activatedAt": ago(600_000), "carried": false, "comments": comments})
}

async fn summon(rt: &Arc<Runtime>, slug: &str, thread_id: &str, edit_capable: bool, comment: Value) -> Seen {
    let url = format!("{URL_BASE}{slug}");
    per_thread(rt, slug, &url, &url, &thread(thread_id, edit_capable, vec![]), false, None, false, false).await;
    scan_state(|state| state.artifacts.get_mut(slug).unwrap().baselined = true);
    per_thread(rt, slug, &url, &url, &thread(thread_id, edit_capable, vec![comment]), true, None, false, false).await
}

fn user_text(body: &Value) -> String {
    match &body["messages"][0]["content"] {
        Value::String(text) => text.clone(),
        blocks => blocks.as_array().into_iter().flatten().filter_map(|block| block["text"].as_str()).collect::<Vec<_>>().join("\n"),
    }
}

fn system_text(body: &Value) -> String {
    body["system"].as_array().into_iter().flatten().filter_map(|block| block["text"].as_str()).collect::<Vec<_>>().join("\n")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_session_that_allows_replies_composes_the_reply_and_posts_it_through_its_own_call() {
    let (port, requests) = fake_messages(vec!["  Purple it is \u{2014} I'll update the header.  "]);
    let rt = runtime(port);
    let slug = "5c6d7e8f-0000-4000-8000-0000000000b1";
    let url = format!("{URL_BASE}{slug}");
    let thread_id = "6d7e8f90-0000-4000-8000-0000000000c1";
    watch_calls(slug);

    assert!(summon(&rt, slug, thread_id, false, human("c1", "Could the header be purple?")).await == Seen::Done);

    let body = requests.recv_timeout(Duration::from_secs(10)).expect("a compose request");
    assert!(system_text(&body).contains("You write single comment replies on artifact comment threads. Output only the reply text."), "{body}");
    let ask = user_text(&body);
    assert!(ask.contains("Could the header be purple?"), "{ask}");
    assert!(ask.contains("You are a reply-only composer with NO tools: you CANNOT edit the artifact"), "{ask}");
    assert_eq!(body["tools"], json!([]));
    if crate::model::rejects_disabled_thinking("claude-haiku-5-5") {
        assert_eq!(body["max_tokens"], 6144);
        assert!(body.get("thinking").is_none(), "{body}");
    } else {
        assert_eq!(body["max_tokens"], 1024);
        assert_eq!(body["thinking"], json!({"type": "disabled"}));
    }

    let made = calls(slug);
    assert_eq!(made.len(), 1, "{made:?}");
    assert!(made[0].0.starts_with(&format!("autoreact-{thread_id}-")), "{}", made[0].0);
    assert_eq!(made[0].1, json!({"action": "reply", "url": url, "thread_id": thread_id, "text": "Purple it is \u{2014} I'll update the header."}));

    assert!(scan_state(|state| state.artifacts[slug].threads[thread_id].own_reply_ids.contains("c0ffee01")));
    let entry = scan_state(|state| state.coalesced.remove(&format!("auto-replied\n{slug}"))).expect("a coalesced notice");
    super::flush(&rt, entry);
    let told = rt.waiting_notification_texts();
    let notice = told.iter().find(|text| text.contains("artifact-auto-react")).expect("the notice");
    assert!(notice.starts_with(&format!("<task-notification>\n<task-type>artifact-auto-react</task-type>\n<summary>Auto-replied to comment thread on Artifact: {url}</summary>\nAuto-replied to thread {thread_id} on artifact {url} \u{2014} a reply only: it may answer a question, but nothing in the artifact was changed. If the thread asks for a change to the artifact, read the thread and make the change yourself if appropriate. The auto-posted reply (comment c0ffee01) is already in the thread")), "{notice}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_edit_capable_thread_on_a_page_published_from_a_file_is_handed_to_the_session() {
    let (port, requests) = fake_messages(Vec::new());
    let rt = runtime(port);
    let slug = "5c6d7e8f-0000-4000-8000-0000000000b2";
    let url = format!("{URL_BASE}{slug}");
    let thread_id = "6d7e8f90-0000-4000-8000-0000000000c2";
    let source = std::env::temp_dir().join(format!("report-{}.html", uuid::Uuid::new_v4()));
    super::super::super::artifact_frame::note_page(&source, slug, "Report");
    watch_calls(slug);

    summon(&rt, slug, thread_id, true, human("c1", "Swap the two charts")).await;

    assert!(requests.recv_timeout(Duration::from_millis(300)).is_err());
    assert!(calls(slug).is_empty());
    let told = rt.waiting_notification_texts();
    let notice = told.iter().find(|text| text.contains("artifact-auto-react")).expect("the hand-off");
    assert!(notice.contains(&format!(
        "<summary>Comments are waiting on Artifact: {url}</summary> A human comment sent to Claude is waiting on thread {thread_id} of artifact {url}. No automatic reply was posted and no automatic edit was attempted: this session publishes the artifact from {}, so a requested change belongs in that source",
        source.display()
    )), "{notice}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_composed_patch_publishes_with_its_edit_grant_then_posts_the_summary() {
    let decision = r#"{"action":"edit","edits":[{"find":"<h1>Sales</h1>","replace":"<h1 style=\"color:purple\">Sales</h1>"}],"reply":"Changed the header colour to purple."}"#;
    let (port, requests) = fake_messages(vec![decision]);
    let rt = runtime(port);
    let slug = "5c6d7e8f-0000-4000-8000-0000000000b3";
    let url = format!("{URL_BASE}{slug}");
    let thread_id = "6d7e8f90-0000-4000-8000-0000000000c3";
    watch_calls(slug);
    let comment = human("c9", "Make the header purple");
    let turn = Turn {
        slug: slug.into(),
        url: url.clone(),
        name: url.clone(),
        thread: thread(thread_id, true, vec![comment.clone()]),
        trigger: "fresh",
        summons: vec![comment],
        trigger_comment: Some("c9".into()),
        declare: true,
        continues: None,
        recheck: None,
        not_by_rule: true,
        summon: Summon { slug: slug.into(), thread_id: thread_id.into(), gesture_at: None },
    };
    scan_state(|state| {
        state.artifacts.entry(slug.into()).or_default().threads.entry(thread_id.into()).or_default();
    });
    let editability = json!({"editable": true, "modelOutputCap": 32000, "read": {"err": null, "html": "<main><h1>Sales</h1><p>Q3</p></main>", "ver": "1765300000-abc", "bytes": 36, "title": "Sales", "audience": "owner"}});

    let Composed::Edit { content, reply, source_ver, favicon, title } = compose_edit(&rt, &turn, &editability).await else { panic!("an edit") };
    let body = requests.recv_timeout(Duration::from_secs(10)).expect("a compose request");
    assert!(system_text(&body).contains("You decide and compose artifact comment-thread responses, optionally with an artifact edit. Output only the decision JSON object."), "{body}");
    let ask = user_text(&body);
    assert!(ask.contains("is the CURRENT SOURCE of an artifact you maintain") && ask.contains("<main><h1>Sales</h1><p>Q3</p></main>"), "{ask}");
    assert!(ask.contains("You are an edit-capable composer for this thread"), "{ask}");
    assert_eq!(content, "<main><h1 style=\"color:purple\">Sales</h1><p>Q3</p></main>");

    publish_edit(&rt, &turn, &content, &reply, source_ver, favicon, title).await;
    let made = calls(slug);
    assert_eq!(made.len(), 2, "{made:?}");
    assert!(made[0].0.starts_with(&format!("autoedit-{thread_id}-")), "{}", made[0].0);
    assert_eq!(made[0].1["url"], url);
    assert_eq!(made[0].1["title"], "Sales");
    assert_eq!(made[0].1["content"], content);
    assert_eq!(made[0].1["attribution"], json!({"grant": {"thread_id": thread_id, "comment_id": "c9"}, "base": "1765300000-abc"}));
    assert_eq!(made[1].1, json!({"action": "reply", "url": url, "thread_id": thread_id, "text": "Changed the header colour to purple."}));
    let told = rt.waiting_notification_texts();
    let notice = told.iter().find(|text| text.contains("artifact-auto-react")).expect("the notice");
    assert!(notice.contains(&format!("<summary>Auto-edited Artifact: {url} in response to a comment thread</summary> Auto-edited artifact {url} in response to thread {thread_id} and posted a summary reply (comment c0ffee02). Review the change")), "{notice}");
    assert!(notice.contains("The thread may not be resolved"), "{notice}");
}

#[test]
fn a_refused_or_odd_reply_call_reads_as_the_reference_reads_it() {
    assert_eq!(read_post(Err("Permission denied for Artifact: hook said no".into())), Post::Refused { denial: true });
    assert_eq!(read_post(Ok(ToolOutput::err("thread is resolved"))), Post::Refused { denial: false });
    let answered = |result: Value| {
        let mut output = ToolOutput::ok("x");
        output.result = Some(result);
        read_post(Ok(output))
    };
    assert_eq!(answered(json!({"replied": false, "thread_id": "t", "page_owns_threads": true})), Post::NotActivated { page_owns: true });
    assert_eq!(answered(json!({"replied": false, "summon_answered": true})), Post::AnsweredElsewhere);
    assert_eq!(answered(json!({"replied": false, "already_answered": true})), Post::AnsweredPostTime);
    assert_eq!(answered(json!({"ok": true})), Post::UnexpectedShape);
}
