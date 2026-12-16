use super::*;
use crate::tools::ToolOutput;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;

const SLUG: &str = "3e1b0f85-8c9d-4e6f-a1b2-c3d4e5f60718";
const OTHER_ORG_SLUG: &str = "4f2c1a96-9dae-4f70-b2c3-d4e5f6071829";

fn token() -> String {
    let account = base64::Engine::encode(&base64::engine::general_purpose::URL_SAFE_NO_PAD, "5a6b7c8d-1e2f-4a3b-8c4d-5e6f7a8b9c0d");
    format!("{account}.org1.claude_agent.v1.{}.sig", chrono::Utc::now().timestamp() + 900)
}

fn now_ver(offset: i64) -> String {
    format!("{}-abc{offset}", chrono::Utc::now().timestamp() - 100 + offset)
}

fn fake_api(boot_status: u16, boot: serde_json::Value, frames: Vec<String>) -> (u16, std::sync::mpsc::Receiver<String>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let (seen, heard) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { return };
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut head = Vec::new();
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                    break;
                }
                head.push(line.trim_end().to_string());
            }
            let first = head.first().cloned().unwrap_or_default();
            let _ = seen.send(first.clone());
            if first.starts_with("GET /api/frame/sync") {
                let key = head.iter().find_map(|line| line.strip_prefix("Sec-WebSocket-Key: ")).unwrap_or_default().to_string();
                let protocols = head.iter().find_map(|line| line.strip_prefix("Sec-WebSocket-Protocol: ")).unwrap_or_default().to_string();
                let _ = seen.send(format!("protocols {protocols}"));
                let digest = ring::digest::digest(&ring::digest::SHA1_FOR_LEGACY_USE_ONLY, format!("{key}258EAFA5-E914-47DA-95CA-C5AB0DC85B11").as_bytes());
                let accept = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, digest.as_ref());
                let _ = write!(stream, "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\nSec-WebSocket-Protocol: frame-sync.v1\r\n\r\n");
                for frame in &frames {
                    let mut out = vec![0x81u8];
                    let bytes = frame.as_bytes();
                    if bytes.len() < 126 {
                        out.push(bytes.len() as u8);
                    } else {
                        out.push(126);
                        out.extend_from_slice(&(bytes.len() as u16).to_be_bytes());
                    }
                    out.extend_from_slice(bytes);
                    let _ = stream.write_all(&out);
                }
                let mut sink = [0u8; 256];
                while stream.read(&mut sink).unwrap_or(0) > 0 {}
                return;
            }
            let body = boot.to_string();
            let _ = write!(stream, "HTTP/1.1 {boot_status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len());
        }
    });
    (port, heard)
}

fn link(port: u16) -> Link {
    Link { base: format!("http://127.0.0.1:{port}"), edge: format!("http://127.0.0.1:{port}"), token: "test-token".into() }
}

fn arm(slug: &str) -> Arm {
    Arm { slug: slug.into(), url: format!("https://claude.ai/code/artifact/{slug}"), explicit: true, armed_via: "watch", announce: false, stop_latched: false, wire: true, require_editor: false }
}

fn runtime() -> Arc<Runtime> {
    let dir = std::env::temp_dir().join(format!("artifact-watch-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    Arc::new(Runtime::for_test(&dir))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_version_published_elsewhere_starts_no_turn_and_rides_the_next_result() {
    let rt = runtime();
    let booted_ver = now_ver(0);
    let newer = now_ver(50);
    let frame = json!({"kind": "ctrl:invalidate", "payload": {"tag": "INVALIDATE_TAG_LIVE", "ver": newer}}).to_string();
    let (port, seen) = fake_api(200, json!({"ver": booted_ver, "assetToken": "asset", "syncClient": true, "syncToken": token(), "perm": {"role": "owner"}}), vec![frame]);

    let armed = subscribe(&rt, link(port), arm(SLUG)).await;
    assert_eq!(armed["outcome"], "armed", "{armed}");
    let boot_line = seen.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(boot_line.starts_with(&format!("GET /api/frame/{SLUG}?via=model_read&bk=probe&peer=agent&live=sync&vn=passive ")), "{boot_line}");
    assert!(seen.recv_timeout(Duration::from_secs(5)).unwrap().starts_with("GET /api/frame/sync?slug="));
    assert!(seen.recv_timeout(Duration::from_secs(5)).unwrap().starts_with("protocols frame-sync.v1, "));
    let task = rt.running_tasks().into_iter().find(|task| task.task_type == "monitor_ws").expect("watch task");
    assert_eq!(task.description, format!("live updates for artifact https://claude.ai/code/artifact/{SLUG} (watch requested)"));

    for _ in 0..100 {
        if live(|state| state.supervisors.get(SLUG).and_then(|sup| sup.carried_ver.clone())) == Some(newer.clone()) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(live(|state| state.supervisors.get(SLUG).and_then(|sup| sup.carried_ver.clone())), Some(newer.clone()));
    assert!(!rt.has_pending_notification());

    super::super::artifact_frame::record_viewed(SLUG, &booted_ver, &super::super::artifact_frame::Observer::of(&rt));
    let input = json!({"action": "comments", "url": format!("https://claude.ai/code/artifact/{SLUG}")});
    let mut output = ToolOutput::ok("No comment threads.");
    add_notice(held_before(&input, "main"), &mut output);
    assert_eq!(output.content, format!("[Version {newer} of this artifact was published after the version you have. Before you publish to it, fetch the artifact's URL again and merge your edits onto that version.]\n\nNo comment threads."));
    let mut again = ToolOutput::ok("No comment threads.");
    add_notice(held_before(&input, "main"), &mut again);
    assert_eq!(again.content, "No comment threads.");

    assert!(unwatch(SLUG));
    assert!(rt.running_tasks().iter().all(|task| task.task_type != "monitor_ws"));
    assert_eq!(publish_state(SLUG, "interactive"), "stop_latched");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_artifact_of_another_organization_is_not_watched() {
    let rt = runtime();
    let (port, _seen) = fake_api(403, json!({"error": "forbidden", "reason": "org_mismatch", "owner_org": "6b7c8d9e-2f3a-4b4c-9d5e-6f7a8b9c0d1e"}), Vec::new());
    let mut request = arm(OTHER_ORG_SLUG);
    request.announce = true;
    request.explicit = false;
    request.armed_via = "publish";
    let outcome = subscribe(&rt, link(port), request).await;
    assert_eq!(outcome["reason"], "other_org", "{outcome}");
    let notice = rt.waiting_notification_texts().pop().expect("arm failure notice");
    assert!(notice.contains("<summary>Not watching Artifact: https://claude.ai/code/artifact/"), "{notice}");
    assert!(notice.contains("this Artifact is in another of the user's organizations, or one they are no longer part of, not the one this session is signed in to. This session is NOT watching it and does not keep track of new versions of it; there is nothing to retry until the user runs /login and signs in to that organization, if they still can, and do not claim to be watching it meanwhile."), "{notice}");
}

#[test]
fn the_busy_edge_waits_out_its_debounce_and_repeats_every_thirty_seconds() {
    let start = tokio::time::Instant::now();
    let at = |ms: u64| start + Duration::from_millis(ms);
    let mut activity = Activity::default();
    assert_eq!(activity.open(false, at(0)), None);
    assert_eq!(activity.poll(true, at(0)), None);
    assert_eq!(activity.poll(true, at(99)), None);
    assert_eq!(activity.poll(true, at(100)), Some(120));
    assert_eq!(activity.poll(true, at(30_099)), None);
    assert_eq!(activity.poll(true, at(30_100)), Some(120));
    assert_eq!(activity.poll(false, at(30_200)), None);
    assert_eq!(activity.poll(true, at(30_250)), None);
    assert_eq!(activity.poll(false, at(30_300)), None);
    assert_eq!(activity.poll(false, at(30_400)), Some(0));
    assert_eq!(activity.poll(false, at(90_000)), None);
    assert_eq!(Activity::default().open(true, at(0)), Some(120));
    assert_eq!(activity_frame(SLUG, 0), format!(r#"{{"kind":"activity","slug":"{SLUG}","payload":{{"busyS":0}}}}"#));
}
