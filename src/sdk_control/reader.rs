use crate::util::ValueExt;
use std::collections::VecDeque;
use std::sync::atomic::Ordering;
use std::sync::Arc;

use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

use super::{transport, Dispatcher, InboundFrame, Request, SessionHandle};
use crate::tools::Runtime;
use crate::transcript::InputContent;

enum Item {
    User(InputContent, Option<String>, Option<Vec<String>>, Marks),
    Request { id: String, request: Request, cancel: CancellationToken },
    Failed(String),
}

#[derive(Clone)]
struct Marks {
    synthetic: bool,
    human: bool,
    priority: crate::transcript::QueuePriority,
    client_platform: Option<String>,
    not_typed: bool,
    bridge: bool,
}

fn frame_priority(line: &str) -> crate::transcript::QueuePriority {
    serde_json::from_str::<serde_json::Value>(line)
        .ok()
        .and_then(|frame| frame.str_at("priority").and_then(crate::transcript::QueuePriority::parse))
        .unwrap_or_default()
}

fn frame_client_platform(line: &str) -> Option<String> {
    let frame = serde_json::from_str::<serde_json::Value>(line).ok()?;
    frame.str_at("client_platform").map(str::to_string)
}

static PLATFORMS: std::sync::Mutex<Vec<(String, String)>> = std::sync::Mutex::new(Vec::new());

pub(crate) fn note_client_platform(queued_uuid: &str, platform: &str) {
    PLATFORMS.lock().unwrap_or_else(|error| error.into_inner()).push((queued_uuid.to_string(), platform.to_string()));
}

#[cfg(test)]
pub(crate) fn noted_client_platform(queued_uuid: &str) -> Option<String> {
    PLATFORMS.lock().unwrap_or_else(|error| error.into_inner()).iter().find(|(uuid, _)| uuid == queued_uuid).map(|(_, platform)| platform.clone())
}

pub(crate) fn begin_turn(queued: Option<&[crate::transcript::Queued]>) {
    let mut platforms = PLATFORMS.lock().unwrap_or_else(|error| error.into_inner());
    let items = queued.unwrap_or_default();
    let platform = items.first().and_then(|first| platforms.iter().find(|(uuid, _)| *uuid == first.uuid)).map(|(_, platform)| platform.clone());
    platforms.retain(|(uuid, _)| !items.iter().any(|item| item.uuid == *uuid));
    drop(platforms);
    crate::skills::code_review::note_message_client_platform(platform.as_deref());
    crate::prompt::note_client_platform(platform.as_deref());
    crate::tools::bashdiff::note_turn_client(platform.as_deref());
}

static SYNTHETIC: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

pub(crate) fn is_synthetic(queued_uuid: &str) -> bool {
    SYNTHETIC.lock().unwrap_or_else(|error| error.into_inner()).iter().any(|uuid| uuid == queued_uuid)
}

fn frame_is_synthetic(line: &str) -> bool {
    serde_json::from_str::<serde_json::Value>(line)
        .is_ok_and(|frame| frame.bool_at("isSynthetic") == Some(true))
}

static NOT_TYPED: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

pub(crate) fn is_not_typed(queued_uuid: &str) -> bool {
    NOT_TYPED.lock().unwrap_or_else(|error| error.into_inner()).iter().any(|uuid| uuid == queued_uuid)
}

static BRIDGE: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

pub(crate) fn is_bridge_origin(queued_uuid: &str) -> bool {
    BRIDGE.lock().unwrap_or_else(|error| error.into_inner()).iter().any(|uuid| uuid == queued_uuid)
}

fn frame_origin(line: &str) -> Option<crate::scheduled_firing::SdkOrigin> {
    let frame = serde_json::from_str::<serde_json::Value>(line).ok()?;
    crate::scheduled_firing::sdk_origin(frame.get("origin"))
}

fn framed_for_origin(origin: Option<&crate::scheduled_firing::SdkOrigin>, content: InputContent) -> InputContent {
    if !matches!(origin, Some(crate::scheduled_firing::SdkOrigin::ScheduledTrigger { .. })) {
        return content;
    }
    match crate::scheduled_firing::frame_sdk_content(origin, content.as_value()) {
        serde_json::Value::String(text) => InputContent::Text(text),
        framed => serde_json::from_value::<Vec<crate::api::ContentBlock>>(framed).map_or(content, InputContent::Blocks),
    }
}

const FINISH_DETACHED: std::time::Duration = std::time::Duration::from_secs(10);

/// The most characters (UTF-16 units) stream-json input may carry with no
/// newline: 2.1.337 `M7i=268435456` (@375644403), the default `maxLineChars`.
const MAX_LINE_CHARS: usize = 268_435_456;

/// 2.1.337 `fe` (@375644403); the same text is in 2.1.346 at @86931636.
fn overlong_input(max: usize) -> String {
    let megabytes = (max as f64 / 1024.0 / 1024.0).round() as u64;
    format!("Error: stream-json input carried over {megabytes}M characters with no newline. Each stream-json message must be a single newline-terminated JSON line: either the producer is not newline-terminating its messages, or one message exceeded this budget.")
}

/// Input that went past `MAX_LINE_CHARS` with no newline.
struct Overlong;

/// Stdin split into lines as `BufRead::lines` does, with the reference's
/// per-line budget (2.1.337 @375657314): a read with no newline that takes the
/// unfinished line past the budget is fatal at once; after a read with a
/// newline, the complete lines go first and then the unfinished rest is judged.
struct InputLines<R> {
    input: R,
    max: usize,
    buffer: Vec<u8>,
    /// Where the unread part of `buffer` starts.
    start: usize,
    /// `buffer` up to here holds no newline past `start`.
    searched: usize,
    /// UTF-16 units in the unfinished line at the end of `buffer`.
    units: usize,
    overlong: bool,
    ended: bool,
}

impl<R: std::io::Read> InputLines<R> {
    fn new(input: R, max: usize) -> Self {
        InputLines { input, max, buffer: Vec::new(), start: 0, searched: 0, units: 0, overlong: false, ended: false }
    }

    /// The line from the read position to `end`, which is a newline or the
    /// end of the input. The reference splits on `\n` alone, so a `\r` before
    /// it stays in the line (and in the length a parse error reports); invalid
    /// UTF-8 ends the input, as `lines()` did.
    fn take_line(&mut self, end: usize) -> Option<Result<String, Overlong>> {
        let line = std::str::from_utf8(&self.buffer[self.start..end]).map(str::to_string);
        self.start = (end + 1).min(self.buffer.len());
        match line {
            Ok(line) => Some(Ok(line)),
            Err(_) => {
                self.ended = true;
                None
            }
        }
    }
}

fn utf16_units(bytes: &[u8]) -> usize {
    bytes.iter().map(|byte| usize::from(byte & 0xc0 != 0x80) + usize::from(*byte >= 0xf0)).sum()
}

impl<R: std::io::Read> Iterator for InputLines<R> {
    type Item = Result<String, Overlong>;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            if self.ended {
                return None;
            }
            // Only bytes after the last search can hold a newline.
            let from = self.start.max(self.searched);
            if let Some(at) = self.buffer[from..].iter().position(|byte| *byte == b'\n') {
                return self.take_line(from + at);
            }
            if self.overlong {
                self.ended = true;
                return Some(Err(Overlong));
            }
            self.buffer.drain(..self.start);
            self.start = 0;
            self.searched = self.buffer.len();
            let mut chunk = [0u8; 65536];
            let read = match self.input.read(&mut chunk) {
                Ok(read) => read,
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => 0,
            };
            if read == 0 {
                self.ended = true;
                if self.buffer.is_empty() {
                    return None;
                }
                return self.take_line(self.buffer.len());
            }
            let chunk = &chunk[..read];
            self.buffer.extend_from_slice(chunk);
            match chunk.iter().rposition(|byte| *byte == b'\n') {
                Some(last) => {
                    self.units = utf16_units(&chunk[last + 1..]);
                    self.overlong = self.units > self.max;
                }
                None => {
                    self.units += utf16_units(chunk);
                    if self.units > self.max {
                        self.ended = true;
                        return Some(Err(Overlong));
                    }
                }
            }
        }
    }
}

pub fn start(rt: Arc<Runtime>, session: SessionHandle) -> oneshot::Sender<()> {
    let (ack_tx, ack_rx) = oneshot::channel();
    let (tx, rx) = mpsc::unbounded_channel();
    transport::opened();
    crate::send_now::print::install(rt.clone(), session.clone());
    let reader_rt = rt.clone();
    std::thread::spawn(move || {
        let stdin = std::io::stdin();
        // The line `--await-initialize` read at launch is the input's first.
        let launch_line = super::launch::take_first_line().map(Ok::<String, Overlong>);
        for line in launch_line.into_iter().chain(InputLines::new(stdin.lock(), MAX_LINE_CHARS)) {
            let Ok(line) = line else {
                let _ = tx.send(Item::Failed(overlong_input(MAX_LINE_CHARS)));
                break;
            };
            let frame = match crate::output::parse_inbound_frame(&line) {
                Ok(frame) => frame,
                Err(error) => {
                    let _ = tx.send(Item::Failed(error.to_string()));
                    break;
                }
            };
            match frame {
                InboundFrame::Response(value) => {
                    transport::deliver_response(&value);
                }
                InboundFrame::Cancel(request_id) => {
                    transport::cancel_serving(&request_id);
                }
                InboundFrame::KeepAlive | InboundFrame::Ignored => {}
                InboundFrame::QueuedNotification => crate::skills::debug_log_at(
                    "WARN",
                    "[queued-notifications] queued_notification on a non-remote transport \u{2014} dropping without ack",
                ),
                InboundFrame::Request { id, request } => {
                    let cancel = transport::begin_serving(&id);
                    let _ = tx.send(Item::Request { id, request, cancel });
                }
                InboundFrame::User(content, client_uuid, denied) => {
                    let origin = frame_origin(&line);
                    if let (Some(origin), Some(client)) = (&origin, &client_uuid) {
                        super::session::lifecycle::note_origin(client, origin);
                    }
                    let content = framed_for_origin(origin.as_ref(), content);
                    let marks = Marks {
                        synthetic: frame_is_synthetic(&line),
                        human: matches!(origin, Some(crate::scheduled_firing::SdkOrigin::Human)),
                        priority: frame_priority(&line),
                        client_platform: frame_client_platform(&line),
                        not_typed: serde_json::from_str::<serde_json::Value>(&line).is_ok_and(|frame| crate::workflow_request_relay::frame_not_typed(&frame)),
                        bridge: false,
                    };
                    let _ = tx.send(Item::User(content, client_uuid, denied, marks));
                }
            }
        }
        transport::mark_input_ended();
        if transport::closed() {
            reader_rt.abort.store(true, Ordering::SeqCst);
        }
    });
    tokio::spawn(ingest(rt, session, rx, ack_rx));
    ack_tx
}

pub(crate) fn enqueue_meta(rt: &Runtime, text: String) {
    let marks = Marks { synthetic: true, human: false, priority: crate::transcript::QueuePriority::Later, client_platform: None, not_typed: false, bridge: false };
    enqueue(rt, InputContent::Text(text), None, None, marks);
}

pub(crate) fn enqueue_remote(rt: &Runtime, prompt: InputContent, client_uuid: Option<String>, human: bool) {
    let marks = Marks { synthetic: !human, human, priority: crate::transcript::QueuePriority::Next, client_platform: None, not_typed: false, bridge: false };
    enqueue(rt, prompt, client_uuid, None, marks);
}

pub(crate) fn enqueue_bridge(rt: &Runtime, prompt: InputContent, client_uuid: Option<String>, typed: bool, human: bool, uuid: String) {
    let marks = Marks { synthetic: !human, human, priority: crate::transcript::QueuePriority::Next, client_platform: None, not_typed: human && !typed, bridge: human };
    enqueue_named(rt, prompt, client_uuid, None, marks, uuid);
}

fn enqueue(rt: &Runtime, prompt: InputContent, client_uuid: Option<String>, denied: Option<Vec<String>>, marks: Marks) {
    enqueue_named(rt, prompt, client_uuid, denied, marks, uuid::Uuid::new_v4().to_string());
}

fn enqueue_named(rt: &Runtime, prompt: InputContent, client_uuid: Option<String>, denied: Option<Vec<String>>, marks: Marks, uuid: String) {
    if let Ok(mut guard) = rt.session.lock() {
        if let Some(session) = guard.as_mut() {
            session.record_enqueue_content(&prompt);
        }
    }
    let person = crate::send_now::print::persons_prompt(marks.human, marks.synthetic, &prompt.text_projection(), &rt.cwd());
    let mut queued = crate::transcript::Queued {
        content: prompt,
        uuid,
        delivery: uuid::Uuid::new_v4().to_string(),
        arrived: crate::transcript::now_iso(),
        origin: crate::transcript::QueuedOrigin::User,
        priority: marks.priority,
    };
    crate::send_now::print::take_before_enqueue(&mut queued, person);
    if person {
        crate::send_now::print::note_person(&queued.uuid);
    }
    if marks.synthetic {
        SYNTHETIC.lock().unwrap_or_else(|error| error.into_inner()).push(queued.uuid.clone());
    }
    if marks.not_typed {
        NOT_TYPED.lock().unwrap_or_else(|error| error.into_inner()).push(queued.uuid.clone());
    }
    if marks.bridge {
        BRIDGE.lock().unwrap_or_else(|error| error.into_inner()).push(queued.uuid.clone());
    }
    if let Some(platform) = marks.client_platform {
        note_client_platform(&queued.uuid, &platform);
    }
    if let Some(client) = client_uuid {
        crate::stream_events::note_client_uuid(&queued.uuid, client.clone());
        super::session::lifecycle::queued(&client, &rt.current_conversation_id().unwrap_or_default());
    }
    super::turn_deny::note(&queued.uuid, denied);
    rt.journal_push_queued(&queued);
    let uuid = queued.uuid.clone();
    if let Ok(mut queue) = rt.inbound.lock() {
        let at = crate::send_now::print::queue_position(&queue, queued.priority);
        queue.insert(at, queued);
    }
    rt.inbound_notify.notify_waiters();
    crate::send_now::print::press(&uuid);
    crate::send_now::print::queue_changed();
}

async fn ingest(
    rt: Arc<Runtime>,
    session: SessionHandle,
    mut rx: mpsc::UnboundedReceiver<Item>,
    ack: oneshot::Receiver<()>,
) {
    let mut dispatcher = Dispatcher::new(rt.clone(), session);
    let mut ack = Some(ack);
    // Armed once the first prompt is queued; prompts that arrive meanwhile wait.
    let mut gate: Option<oneshot::Receiver<()>> = None;
    let mut held: VecDeque<(InputContent, Option<String>, Option<Vec<String>>, Marks)> = VecDeque::new();
    let mut ended = false;
    loop {
        if ended && gate.is_none() && held.is_empty() {
            break;
        }
        tokio::select! {
            item = rx.recv(), if !ended => match item {
                None => ended = true,
                Some(Item::Failed(error)) => {
                    if let Ok(mut slot) = rt.inbound_error.lock() {
                        *slot = Some(error);
                    }
                    ended = true;
                }
                Some(Item::User(content, client_uuid, denied, marks)) => {
                    if let Some(refusal) = crate::spare::SPARE.message_refusal() {
                        let session_id = rt.current_conversation_id().unwrap_or_default();
                        transport::write_frame(&crate::output::startup_failure_result(&session_id, refusal, None));
                        continue;
                    }
                    if gate.is_some() {
                        if let Some(client) = &client_uuid {
                            crate::stream_events::note_held_uuid(client);
                        }
                        held.push_back((content, client_uuid, denied, marks));
                    } else {
                        enqueue(&rt, content, client_uuid, denied, marks);
                        if let Some(ack) = ack.take() {
                            gate = Some(ack);
                        }
                    }
                }
                Some(Item::Request { id, request, cancel }) => dispatcher.dispatch(id, request, cancel).await,
            },
            // The acknowledgement, or the loop dropping it unanswered.
            _ = async { let _ = gate.as_mut().unwrap().await; }, if gate.is_some() => {
                gate = None;
                while let Some((content, client_uuid, denied, marks)) = held.pop_front() {
                    if let Some(client) = &client_uuid {
                        crate::stream_events::forget_held_uuid(client);
                    }
                    enqueue(&rt, content, client_uuid, denied, marks);
                }
            }
        }
    }
    dispatcher.finish(FINISH_DETACHED).await;
    rt.inbound_eof.store(true, Ordering::SeqCst);
    rt.inbound_notify.notify_waiters();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scheduled_firing::SdkOrigin;

    /// Hands out the chunks given, one per read.
    struct Chunks(VecDeque<Vec<u8>>);

    impl std::io::Read for Chunks {
        fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
            let Some(mut chunk) = self.0.pop_front() else { return Ok(0) };
            let rest = chunk.split_off(chunk.len().min(out.len()));
            out[..chunk.len()].copy_from_slice(&chunk);
            if !rest.is_empty() {
                self.0.push_front(rest);
            }
            Ok(chunk.len())
        }
    }

    fn lines(chunks: &[&str], max: usize) -> Vec<Result<String, ()>> {
        let chunks = Chunks(chunks.iter().map(|chunk| chunk.as_bytes().to_vec()).collect());
        InputLines::new(chunks, max).map(|line| line.map_err(|Overlong| ())).collect()
    }

    fn ok(lines: &[&str]) -> Vec<Result<String, ()>> {
        lines.iter().map(|line| Ok(line.to_string())).collect()
    }

    #[test]
    fn stream_json_input_past_the_line_budget_is_refused() {
        // Lines split on `\n` alone, as the reference splits them; a final
        // unterminated line is read too.
        assert_eq!(lines(&["a\r\nb", "c\n\nd"], 8), ok(&["a\r", "bc", "", "d"]));
        // A read with no newline: the unfinished line may reach the budget, not pass it.
        assert_eq!(lines(&["12345", "678", "9", "\n"], 8), vec![Err(())]);
        assert_eq!(lines(&["12345", "678", "\nx"], 8), ok(&["12345678", "x"]));
        // A read with a newline: the lines before it go first, then the rest is judged.
        assert_eq!(lines(&["one\n123456789", "\n"], 8), [ok(&["one"]), vec![Err(())]].concat());
        assert_eq!(lines(&["one\n12345678", "\n"], 8), ok(&["one", "12345678"]));
        // A line that passes the budget in the read that also ends it is read whole, as in the reference.
        assert_eq!(lines(&["1234", "56789\n"], 8), ok(&["123456789"]));
        // Characters are UTF-16 units: é is one, 🦀 is two.
        assert_eq!(lines(&["\u{e9}\u{e9}\u{e9}\u{1f980}\u{1f980}", "\n"], 7), ok(&["\u{e9}\u{e9}\u{e9}\u{1f980}\u{1f980}"]));
        assert_eq!(lines(&["\u{e9}\u{e9}\u{e9}\u{1f980}\u{1f980}", "\n"], 6), vec![Err(())]);
        assert_eq!(MAX_LINE_CHARS, 268_435_456);
        assert_eq!(
            overlong_input(MAX_LINE_CHARS),
            "Error: stream-json input carried over 256M characters with no newline. Each stream-json message must be a single newline-terminated JSON line: either the producer is not newline-terminating its messages, or one message exceeded this budget."
        );
    }

    #[test]
    fn a_line_that_is_not_json_is_refused_as_the_reference_refuses_it() {
        let refused = |line: &str| crate::output::parse_inbound_frame(line).err().map(|error| error.to_string());
        let text = |kind: &str, chars: usize| Some(format!("Error parsing streaming input line (type={kind}, {chars} chars): SyntaxError"));
        assert_eq!(refused("nope"), text("unknown", 4));
        // The length is the raw line's in UTF-16 units, a `\r` and spaces included, after a byte order mark.
        assert_eq!(refused("nope\r"), text("unknown", 5));
        assert_eq!(refused("  nope  "), text("unknown", 8));
        assert_eq!(refused("\u{feff}nope"), text("unknown", 4));
        assert_eq!(refused("{\"type\":\"us\u{e9}r\" \u{1f600}"), text("unknown", 17));
        // The type is the first `"type"` key followed by 1 to 40 word characters.
        assert_eq!(refused("{\"type\":\"user\", oops"), text("user", 20));
        assert_eq!(refused("{\"type\" :\t\"control_request\" oops"), text("control_request", 32));
        assert_eq!(refused("{\"type\":\"a b\",\"type\":\"user\""), text("user", 27));
        assert_eq!(refused(&format!("{{\"type\":\"{}\"", "a".repeat(41))), text("unknown", 51));
        assert_eq!(refused("\"type\"type\":\"x\""), text("x", 15));
        // JSON.parse allows only JSON whitespace around the value; a line of nothing else is skipped.
        assert_eq!(refused("\u{a0}{}"), text("unknown", 3));
        assert!(matches!(crate::output::parse_inbound_frame(" \u{feff}\u{a0}\r"), Ok(crate::sdk_control::InboundFrame::Ignored)));
        assert!(crate::output::parse_inbound_frame("\u{feff}{\"type\":\"keep_alive\"}\r").is_ok());
    }

    #[test]
    fn a_scheduled_fire_frame_keeps_its_origin_for_the_turn() {
        let fire = SdkOrigin::ScheduledTrigger { fire_reason: Some("cron".into()) };
        let framed = framed_for_origin(Some(&fire), InputContent::Text("check the build".into()));
        assert_eq!(framed.text_projection(), crate::scheduled_firing::frame_scheduled_trigger("check the build"));
        let plain = framed_for_origin(Some(&SdkOrigin::Human), InputContent::Text("hi".into()));
        assert_eq!(plain.text_projection(), "hi");

        crate::sdk_control::session::lifecycle::note_origin("client-fire", &fire);
        crate::sdk_control::session::lifecycle::note_origin("client-human", &SdkOrigin::Human);
        let origin = crate::sdk_control::session::lifecycle::take_turn_origin(&["client-human".into(), "client-fire".into()]);
        assert_eq!(origin, serde_json::json!({"kind": "task-notification", "subkind": "scheduled-trigger", "fireReason": "cron"}));
        let again = crate::sdk_control::session::lifecycle::take_turn_origin(&["client-fire".into()]);
        assert_eq!(again, serde_json::json!({"kind": "human"}));
    }

    #[test]
    fn a_turn_runs_for_the_client_its_first_prompt_came_from() {
        let queued = |uuid: &str| crate::transcript::Queued {
            content: InputContent::Text("review".into()),
            uuid: uuid.into(),
            delivery: String::new(),
            arrived: String::new(),
            origin: crate::transcript::QueuedOrigin::User,
            priority: Default::default(),
        };
        let line = r#"{"type":"user","client_platform":"desktop_app","message":{"role":"user","content":"hi"}}"#;
        assert_eq!(frame_client_platform(line).as_deref(), Some("desktop_app"));
        assert_eq!(frame_client_platform(r#"{"type":"user","client_platform":7}"#), None);
        PLATFORMS.lock().unwrap().push(("platform-first".into(), "desktop_app".into()));
        PLATFORMS.lock().unwrap().push(("platform-second".into(), "web_claude_ai".into()));
        let facts = || crate::skills::code_review::RouteFacts::live(false, false, true).client_platform;
        begin_turn(Some(&[queued("platform-first"), queued("platform-second")]));
        assert_eq!(facts().as_deref(), Some("desktop_app"));
        assert!(!PLATFORMS.lock().unwrap().iter().any(|(uuid, _)| uuid.starts_with("platform-")), "the batch's entries are spent");
        begin_turn(None);
        assert_eq!(facts(), None);
    }
}
