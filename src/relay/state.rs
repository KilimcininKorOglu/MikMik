//! What the relay knows about the connected sessions. All of it lives in
//! memory: a relay that restarts gets the sessions back from their computers.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use serde_json::{json, Map, Value};
use tokio::sync::watch;

use super::events::{self, Approval, Change, Message};
use crate::http_service::session::{constant_time_eq, random_token, sha256};
use crate::util::ValueExt;

const MAX_SESSIONS: usize = 64;
const MAX_EVENTS: usize = 2_000;
const MAX_EVENT_BYTES: usize = 32 * 1024 * 1024;
const MAX_QUEUED: usize = 100;
const MAX_APPROVALS: usize = 100;
const MAX_KEYS: usize = 10_000;
/// How many replaced worker tokens a session remembers.
const MAX_REPLACED: usize = 8;
/// The most event text that one part of a stream carries.
const PAGE_BYTES: usize = 256 * 1024;
const FIELD_LIMIT: usize = 1_000;
const TEXT_LIMIT: usize = 256 * 1024;

pub const MAX_MESSAGE_BYTES: usize = 5 * 1024 * 1024;
const MAX_MESSAGE_FILES: usize = 16;
const MAX_STORED_BYTES: usize = 64 * 1024 * 1024;

/// A computer sends a signal every 20 seconds.
const OFFLINE_AFTER: Duration = Duration::from_secs(60);
const FORGOTTEN_AFTER: Duration = Duration::from_secs(15 * 60);
const TAKEN_FILE_KEPT: Duration = Duration::from_secs(60);
const UNSENT_FILE_KEPT: Duration = Duration::from_secs(10 * 60);

#[derive(Debug, PartialEq)]
pub struct Refusal {
    pub status: u16,
    pub kind: &'static str,
    pub message: String,
}

pub fn refuse<T>(status: u16, kind: &'static str, message: &str) -> Result<T, Refusal> {
    Err(Refusal { status, kind, message: message.to_string() })
}

fn no_session<T>() -> Result<T, Refusal> {
    refuse(404, "session_not_found", "This session is not connected to the relay.")
}

fn now_ms() -> u64 {
    chrono::Utc::now().timestamp_millis().max(0) as u64
}

/// The next number of a sequence. It follows the clock, so the numbers of a
/// relay that restarted are above every number that it gave before.
fn following(last: u64) -> u64 {
    now_ms().max(last + 1)
}

struct Event {
    seq: u64,
    kind: &'static str,
    data: String,
}

impl Event {
    fn frame(&self) -> String {
        format!("event: {}\nid: {}\ndata: {}\n\n", self.kind, self.seq, self.data)
    }
}

fn frame(kind: &str, data: &Value) -> String {
    format!("event: {kind}\ndata: {data}\n\n")
}

/// One part of a stream, and the number that the next part continues after.
#[derive(Debug, Default)]
pub struct Page {
    pub text: String,
    pub cursor: u64,
}

struct Log {
    events: VecDeque<Event>,
    bytes: usize,
    last: u64,
    /// The highest number that a client can no longer read.
    lost: u64,
}

impl Log {
    fn new() -> Log {
        let start = now_ms();
        Log { events: VecDeque::new(), bytes: 0, last: start, lost: start }
    }

    fn push(&mut self, kind: &'static str, data: &Value) {
        // Only the newest state matters, so it never pushes messages out.
        if kind == "state" {
            self.drop_state();
        }
        self.last = following(self.last);
        let event = Event { seq: self.last, kind, data: data.to_string() };
        self.bytes += event.data.len();
        self.events.push_back(event);
        while self.events.len() > MAX_EVENTS || self.bytes > MAX_EVENT_BYTES {
            let Some(event) = self.events.pop_front() else { break };
            self.bytes -= event.data.len();
            self.lost = event.seq;
        }
    }

    fn drop_state(&mut self) {
        if let Some(index) = self.events.iter().rposition(|event| event.kind == "state") {
            if let Some(event) = self.events.remove(index) {
                self.bytes -= event.data.len();
            }
        }
    }

    fn clear(&mut self) {
        self.events.clear();
        self.bytes = 0;
        self.lost = self.last;
    }

    fn missed(&self, after: u64) -> bool {
        after < self.lost || after > self.last
    }

    fn page(&self, after: u64) -> Page {
        let mut page = Page { text: String::new(), cursor: after };
        let start = self.events.partition_point(|event| event.seq <= after);
        for event in self.events.iter().skip(start) {
            page.text.push_str(&event.frame());
            page.cursor = event.seq;
            if page.text.len() >= PAGE_BYTES {
                break;
            }
        }
        page
    }
}

/// The blocks that a session has shown. A computer sends its recent history
/// each time it connects, and only what is new goes to the clients.
#[derive(Default)]
struct Shown {
    keys: HashSet<String>,
    order: VecDeque<String>,
    /// How often each text came in the history of this connection.
    historical: HashMap<String, usize>,
}

impl Shown {
    fn is_new(&mut self, key: &str, repeats: bool, historical: bool) -> bool {
        let key = match (repeats, historical) {
            (false, _) => key.to_string(),
            (true, true) => {
                let count = self.historical.entry(key.to_string()).or_insert(0);
                *count += 1;
                format!("{key}#{count}")
            }
            (true, false) => {
                let mut count = 1;
                while self.keys.contains(&format!("{key}#{count}")) {
                    count += 1;
                }
                format!("{key}#{count}")
            }
        };
        if !self.keys.insert(key.clone()) {
            return false;
        }
        self.order.push_back(key);
        if self.order.len() > MAX_KEYS {
            if let Some(oldest) = self.order.pop_front() {
                self.keys.remove(&oldest);
            }
        }
        true
    }

    fn knows(&self, key: &str) -> bool {
        self.keys.contains(key)
    }
}

fn id_key(id: &str) -> String {
    format!("id:{}", id.to_ascii_lowercase())
}

struct Queued {
    seq: u64,
    event_id: String,
    created_at: String,
    payload: Value,
}

impl Queued {
    fn frame(&self) -> String {
        let envelope = json!({
            "event_id": self.event_id,
            "event_type": self.payload["type"],
            "source": "client",
            "created_at": self.created_at,
            "payload": self.payload,
        });
        format!("event: client_event\nid: {}\ndata: {envelope}\n\n", self.seq)
    }
}

/// How a computer describes its session.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct About {
    pub title: String,
    pub cwd: String,
    pub model: String,
    pub host: String,
}

impl About {
    pub fn read(body: &Value) -> About {
        let field = |pointer: &str| events::cut(body.pointer(pointer).and_then(Value::as_str).unwrap_or_default(), FIELD_LIMIT).0.to_string();
        let first = |a: &str, b: &str| Some(field(a)).filter(|text| !text.is_empty()).unwrap_or_else(|| field(b));
        About { title: field("/title"), cwd: first("/cwd", "/config/cwd"), model: first("/model", "/config/model"), host: field("/host") }
    }

    fn update(&mut self, newer: About) {
        for (old, new) in [
            (&mut self.title, newer.title),
            (&mut self.cwd, newer.cwd),
            (&mut self.model, newer.model),
            (&mut self.host, newer.host),
        ] {
            if !new.is_empty() {
                *old = new;
            }
        }
    }
}

pub struct Session {
    about: About,
    created_at: u64,
    worker: Vec<u8>,
    replaced: VecDeque<Vec<u8>>,
    epoch: u64,
    signal: Instant,
    online: bool,
    status: &'static str,
    permission_mode: Option<String>,
    context: Value,
    /// The state that the clients have.
    told: Value,
    log: Log,
    shown: Shown,
    approvals: Vec<Approval>,
    queue: VecDeque<Queued>,
    queued_seq: u64,
    changed: watch::Sender<()>,
}

impl Session {
    fn new(about: About) -> Session {
        Session {
            about,
            created_at: now_ms(),
            worker: Vec::new(),
            replaced: VecDeque::new(),
            epoch: 0,
            signal: Instant::now(),
            online: true,
            status: "idle",
            permission_mode: None,
            context: Value::Null,
            told: Value::Null,
            log: Log::new(),
            shown: Shown::default(),
            approvals: Vec::new(),
            queue: VecDeque::new(),
            queued_seq: 0,
            changed: watch::channel(()).0,
        }
    }

    fn state(&self) -> Value {
        json!({
            "status": if self.online { self.status } else { "offline" },
            "model": self.about.model,
            "permission_mode": self.permission_mode,
            "context": self.context,
        })
    }

    fn tell(&mut self, kind: &'static str, data: &Value) {
        self.log.push(kind, data);
        self.changed.send_replace(());
    }

    fn tell_state(&mut self) {
        let state = self.state();
        if state != self.told {
            self.tell("state", &state);
            self.told = state;
        }
    }

    fn heard(&mut self) {
        self.signal = Instant::now();
        self.online = true;
        self.tell_state();
    }

    fn retitle(&mut self, title: &str) {
        let title = events::cut(title, FIELD_LIMIT).0;
        if !title.is_empty() && title != self.about.title {
            self.about.title = title.to_string();
            self.tell("title", &json!({"title": title}));
        }
    }

    fn close_approvals(&mut self, closes: impl Fn(&Approval) -> bool) {
        let (closed, kept): (Vec<Approval>, Vec<Approval>) = std::mem::take(&mut self.approvals).into_iter().partition(closes);
        self.approvals = kept;
        for approval in closed {
            self.tell("approval_closed", &json!({"request_id": approval.request_id}));
        }
    }

    fn apply(&mut self, change: Change) {
        match change {
            Change::Message(message) => self.show(message),
            Change::Reset => {
                self.log.clear();
                self.shown = Shown::default();
                self.approvals.clear();
                self.tell("reset", &json!({}));
                self.told = Value::Null;
                self.tell_state();
            }
            Change::Approval(approval) => self.ask(approval),
            Change::ApprovalClosed(id) => self.close_approvals(|approval| approval.request_id == id),
            Change::TurnEnd(end) => self.tell("turn_end", &end),
            Change::Title(title) => self.retitle(&title),
            Change::Facts { model, permission_mode } => {
                if let Some(model) = model {
                    self.about.model = model;
                }
                self.permission_mode = permission_mode.or(self.permission_mode.take());
                self.tell_state();
            }
        }
    }

    fn show(&mut self, message: Message) {
        let known = !self.shown.is_new(&id_key(&message.id), false, false);
        // The echo of a message that a client sent: it is shown already.
        if known && !message.historical {
            return;
        }
        let shown = &mut self.shown;
        let blocks: Vec<Value> = message
            .blocks
            .into_iter()
            .filter(|block| shown.is_new(&block.key, block.repeats, message.historical))
            .map(|block| block.value)
            .collect();
        if known || blocks.is_empty() {
            return;
        }
        self.tell("message", &json!({
            "id": message.id,
            "role": message.role,
            "blocks": blocks,
            "parent_tool_use_id": message.parent,
            "historical": message.historical,
        }));
    }

    fn ask(&mut self, approval: Approval) {
        self.approvals.retain(|pending| pending.request_id != approval.request_id);
        if self.approvals.len() >= MAX_APPROVALS {
            self.approvals.remove(0);
        }
        self.tell("approval", &approval.shown);
        self.approvals.push(approval);
    }

    fn note_worker(&mut self, patch: &Value) {
        if let Some(status) = patch.str_at("worker_status") {
            self.status = match status {
                "running" => "running",
                "requires_action" => "waiting",
                _ => "idle",
            };
        }
        if let Some(metadata) = patch.obj_at("external_metadata") {
            self.note_metadata(metadata);
        }
        if patch.str_at("connection_status") == Some("disconnected") {
            self.online = false;
        }
        self.tell_state();
    }

    fn note_metadata(&mut self, metadata: &Map<String, Value>) {
        let text = |key: &str| metadata.get(key).and_then(Value::as_str).map(str::to_string);
        self.permission_mode = text("permission_mode").or(self.permission_mode.take());
        if let Some(model) = text("model") {
            self.about.model = model;
        }
        if let Some(usage) = metadata.get("context_usage") {
            self.context = json!({"used_tokens": usage["used_tokens"].as_u64(), "max_tokens": usage["max_tokens"].as_u64()});
        }
    }

    fn enqueue(&mut self, payload: Value) -> Result<(), Refusal> {
        if self.queue.len() >= MAX_QUEUED {
            return refuse(429, "queue_full", "Too many messages wait for the computer. Try again when it is back online.");
        }
        self.queued_seq = following(self.queued_seq);
        self.queue.push_back(Queued {
            seq: self.queued_seq,
            event_id: uuid::Uuid::new_v4().to_string(),
            created_at: crate::transcript::now_iso(),
            payload,
        });
        self.changed.send_replace(());
        Ok(())
    }

    fn snapshot(&self) -> String {
        let mut text = frame("title", &json!({"title": self.about.title})) + &frame("state", &self.state());
        for approval in &self.approvals {
            text.push_str(&frame("approval", &approval.shown));
        }
        text
    }

    fn view(&self, id: &str) -> Value {
        let mut view = self.state();
        view["id"] = json!(id);
        view["title"] = json!(self.about.title);
        view["host"] = json!(self.about.host);
        view["cwd"] = json!(self.about.cwd);
        view["created_at"] = json!(self.created_at);
        view["approvals"] = json!(self.approvals.len());
        view
    }
}

struct File {
    id: String,
    session: String,
    name: String,
    is_image: bool,
    bytes: Arc<Vec<u8>>,
    added: Instant,
    sent: bool,
    taken: Option<Instant>,
}

impl File {
    fn kept(&self, now: Instant) -> bool {
        match self.taken {
            Some(taken) => now.duration_since(taken) < TAKEN_FILE_KEPT,
            None => self.sent || now.duration_since(self.added) < UNSENT_FILE_KEPT,
        }
    }
}

fn is_image(bytes: &[u8]) -> bool {
    bytes.starts_with(b"\x89PNG\r\n\x1a\n")
        || bytes.starts_with(b"\xff\xd8\xff")
        || bytes.starts_with(b"GIF8")
        || (bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP"))
}

#[derive(Default)]
struct Inner {
    sessions: HashMap<String, Session>,
    files: Vec<File>,
}

/// A message that a client sends to a session.
pub struct Say {
    pub id: String,
    pub text: String,
    pub files: Vec<String>,
    pub platform: &'static str,
}

/// What a client answers to an approval.
#[derive(Default)]
pub struct Answer {
    pub allow: bool,
    pub for_session: bool,
    pub answers: Option<Map<String, Value>>,
    pub message: Option<String>,
}

pub struct Attached {
    pub token: String,
    pub epoch: u64,
}

#[derive(Default)]
pub struct Store(Mutex<Inner>);

fn valid_id(id: &str) -> bool {
    id.strip_prefix("cse_").is_some_and(|rest| (8..=64).contains(&rest.len()) && rest.bytes().all(|byte| byte.is_ascii_alphanumeric()))
}

impl Store {
    pub fn create(&self, about: About) -> Result<String, Refusal> {
        let mut inner = self.0.lock();
        let id = format!("cse_{}", uuid::Uuid::new_v4().simple());
        insert(&mut inner, &id, about)?;
        Ok(id)
    }

    /// Gives the computer a new worker token. A session that the relay does not
    /// know comes back under the id that its computer names.
    pub fn attach(&self, id: &str, about: About) -> Result<Attached, Refusal> {
        if !valid_id(id) {
            return refuse(400, "invalid_session", "The session id is not valid.");
        }
        let mut inner = self.0.lock();
        if !inner.sessions.contains_key(id) {
            insert(&mut inner, id, About::default())?;
        }
        let Some(session) = inner.sessions.get_mut(id) else { return no_session() };
        let title = about.title.clone();
        session.about.update(About { title: String::new(), ..about });
        session.retitle(&title);
        let token = random_token();
        let old = std::mem::replace(&mut session.worker, sha256(token.as_bytes()));
        if !old.is_empty() {
            session.replaced.push_back(old);
        }
        if session.replaced.len() > MAX_REPLACED {
            session.replaced.pop_front();
        }
        session.epoch = following(session.epoch);
        session.shown.historical.clear();
        // The computer asks again for every approval that it still waits for.
        session.close_approvals(|_| true);
        session.heard();
        // A stream of the replaced worker ends.
        session.changed.send_replace(());
        Ok(Attached { token, epoch: session.epoch })
    }

    pub fn remove(&self, id: &str) {
        let mut inner = self.0.lock();
        inner.sessions.remove(id);
        inner.files.retain(|file| file.session != id);
    }

    pub fn check_worker(&self, id: &str, token: &str) -> Result<(), Refusal> {
        let token = sha256(token.as_bytes());
        let inner = self.0.lock();
        let session = inner.sessions.get(id);
        if session.is_some_and(|session| constant_time_eq(&session.worker, &token)) {
            return Ok(());
        }
        if session.is_some_and(|session| session.replaced.iter().any(|old| constant_time_eq(old, &token))) {
            return refuse(409, "worker_replaced", "Another connection serves this session.");
        }
        refuse(401, "unauthorized", "The worker token is not valid.")
    }

    fn with<T>(&self, id: &str, action: impl FnOnce(&mut Session) -> Result<T, Refusal>) -> Result<T, Refusal> {
        match self.0.lock().sessions.get_mut(id) {
            Some(session) => action(session),
            None => no_session(),
        }
    }

    pub fn heard(&self, id: &str) -> Result<(), Refusal> {
        self.with(id, |session| {
            session.heard();
            Ok(())
        })
    }

    pub fn put_worker(&self, id: &str, patch: &Value) -> Result<(), Refusal> {
        self.with(id, |session| {
            session.signal = Instant::now();
            session.online = true;
            session.note_worker(patch);
            Ok(())
        })
    }

    pub fn take_events(&self, id: &str, body: &Value) -> Result<(), Refusal> {
        self.with(id, |session| {
            session.heard();
            let frames = body.array_at("events").into_iter().flatten().filter_map(|event| event.get("payload"));
            for change in frames.filter_map(events::read) {
                session.apply(change);
            }
            Ok(())
        })
    }

    /// The computer has these messages, so they are not sent again.
    pub fn delivered(&self, id: &str, body: &Value) -> Result<(), Refusal> {
        self.with(id, |session| {
            session.heard();
            let ids: HashSet<&str> = body.array_at("updates").into_iter().flatten().filter_map(|update| update.str_at("event_id")).collect();
            session.queue.retain(|queued| !ids.contains(queued.event_id.as_str()));
            Ok(())
        })
    }

    pub fn rename(&self, id: &str, title: &str) -> Result<(), Refusal> {
        self.with(id, |session| {
            session.retitle(title);
            Ok(())
        })
    }

    pub fn title(&self, id: &str) -> Result<String, Refusal> {
        self.with(id, |session| Ok(session.about.title.clone()))
    }

    pub fn list(&self) -> Vec<Value> {
        let inner = self.0.lock();
        let mut sessions: Vec<(&String, &Session)> = inner.sessions.iter().collect();
        sessions.sort_by(|a, b| b.1.created_at.cmp(&a.1.created_at).then(a.0.cmp(b.0)));
        sessions.into_iter().map(|(id, session)| session.view(id)).collect()
    }

    pub fn watch(&self, id: &str) -> Result<watch::Receiver<()>, Refusal> {
        self.with(id, |session| Ok(session.changed.subscribe()))
    }

    /// Wakes every stream, so each one checks again whether it can continue.
    pub fn wake_all(&self) {
        for session in self.0.lock().sessions.values() {
            session.changed.send_replace(());
        }
    }

    /// The next events for a client. The first page brings the client to the
    /// current state, and starts it over when it missed events.
    pub fn client_page(&self, id: &str, after: u64, first: bool) -> Option<Page> {
        let inner = self.0.lock();
        let session = inner.sessions.get(id)?;
        if !first {
            return Some(if after < session.log.lost { restarted(session) } else { session.log.page(after) });
        }
        if session.log.missed(after) {
            return Some(restarted(session));
        }
        let mut page = session.log.page(after);
        page.text.insert_str(0, &session.snapshot());
        Some(page)
    }

    /// The messages that wait for the computer. None ends the stream of a
    /// worker that another one replaced.
    pub fn worker_page(&self, id: &str, worker: &[u8], after: u64) -> Option<Page> {
        let inner = self.0.lock();
        let session = inner.sessions.get(id).filter(|session| constant_time_eq(&session.worker, worker))?;
        let mut page = Page { text: String::new(), cursor: after };
        for queued in session.queue.iter().filter(|queued| queued.seq > after) {
            page.text.push_str(&queued.frame());
            page.cursor = queued.seq;
        }
        Some(page)
    }

    pub fn add_file(&self, session: &str, name: &str, bytes: Vec<u8>) -> Result<Value, Refusal> {
        if bytes.is_empty() {
            return refuse(400, "empty_file", "The file is empty.");
        }
        let mut inner = self.0.lock();
        if !inner.sessions.contains_key(session) {
            return no_session();
        }
        let now = Instant::now();
        inner.files.retain(|file| file.kept(now));
        let stored: usize = inner.files.iter().map(|file| file.bytes.len()).sum();
        if stored + bytes.len() > MAX_STORED_BYTES {
            return refuse(429, "storage_full", "The relay holds too many files that no computer has taken yet.");
        }
        let name: String = name.chars().filter(|ch| !ch.is_control()).take(200).collect();
        let file = File {
            id: uuid::Uuid::new_v4().to_string(),
            session: session.to_string(),
            name: if name.trim().is_empty() { "file".to_string() } else { name },
            is_image: is_image(&bytes),
            bytes: Arc::new(bytes),
            added: now,
            sent: false,
            taken: None,
        };
        let view = json!({"id": file.id, "name": file.name, "size": file.bytes.len(), "is_image": file.is_image});
        inner.files.push(file);
        Ok(view)
    }

    pub fn take_file(&self, id: &str) -> Option<Arc<Vec<u8>>> {
        let mut inner = self.0.lock();
        let file = inner.files.iter_mut().find(|file| file.id == id && file.sent)?;
        file.taken.get_or_insert_with(Instant::now);
        Some(file.bytes.clone())
    }

    pub fn say(&self, id: &str, say: Say) -> Result<(), Refusal> {
        let mut inner = self.0.lock();
        let Inner { sessions, files } = &mut *inner;
        let Some(session) = sessions.get_mut(id) else { return no_session() };
        // A client repeats a request whose answer it did not get.
        if session.shown.knows(&id_key(&say.id)) {
            return Ok(());
        }
        let attached = attached(files, id, &say)?;
        let mut payload = json!({
            "type": "user",
            "message": {"role": "user", "content": say.text},
            "parent_tool_use_id": null,
            "session_id": id,
            "uuid": say.id,
            "client_platform": say.platform,
        });
        if !attached.is_empty() {
            payload["file_attachments"] = attached.iter().zip(1..).map(|(&index, position)| wire_file(&files[index], position)).collect();
        }
        session.enqueue(payload)?;
        let mut blocks = Vec::new();
        if !say.text.trim().is_empty() {
            blocks.push(json!({"type": "text", "text": say.text}));
        }
        for index in attached {
            files[index].sent = true;
            blocks.push(json!({"type": "file", "name": files[index].name, "is_image": files[index].is_image}));
        }
        session.shown.is_new(&id_key(&say.id), false, false);
        session.shown.is_new(&events::text_key("user", &say.text), true, false);
        session.tell("message", &json!({"id": say.id, "role": "user", "blocks": blocks, "parent_tool_use_id": null, "historical": false}));
        Ok(())
    }

    pub fn decide(&self, id: &str, request_id: &str, answer: Answer) -> Result<(), Refusal> {
        self.with(id, |session| {
            let Some(index) = session.approvals.iter().position(|approval| approval.request_id == request_id) else {
                return refuse(404, "approval_not_found", "This request is not waiting for an answer.");
            };
            let response = decision(&session.approvals[index], answer)?;
            session.enqueue(json!({
                "type": "control_response",
                "session_id": id,
                "response": {"subtype": "success", "request_id": request_id, "response": response},
            }))?;
            session.close_approvals(|approval| approval.request_id == request_id);
            Ok(())
        })
    }

    pub fn interrupt(&self, id: &str) -> Result<(), Refusal> {
        self.with(id, |session| {
            session.enqueue(json!({
                "type": "control_request",
                "session_id": id,
                "request_id": uuid::Uuid::new_v4().to_string(),
                "request": {"subtype": "interrupt"},
            }))
        })
    }

    /// Marks the sessions whose computer went silent and forgets the ones that
    /// did not come back.
    pub fn sweep(&self, now: Instant) {
        let mut inner = self.0.lock();
        let Inner { sessions, files } = &mut *inner;
        sessions.retain(|_, session| now.duration_since(session.signal) < FORGOTTEN_AFTER);
        for session in sessions.values_mut() {
            if session.online && now.duration_since(session.signal) >= OFFLINE_AFTER {
                session.online = false;
                session.tell_state();
            }
        }
        files.retain(|file| sessions.contains_key(&file.session) && file.kept(now));
    }
}

fn insert(inner: &mut Inner, id: &str, about: About) -> Result<(), Refusal> {
    if inner.sessions.len() >= MAX_SESSIONS {
        return refuse(403, "too_many_sessions", "The relay has too many sessions.");
    }
    inner.sessions.insert(id.to_string(), Session::new(about));
    Ok(())
}

fn restarted(session: &Session) -> Page {
    let mut page = session.log.page(session.log.lost);
    page.text = frame("reset", &json!({})) + &session.snapshot() + &page.text;
    page
}

/// The places of a message's files in the store, once they are all in order.
fn attached(files: &[File], session: &str, say: &Say) -> Result<Vec<usize>, Refusal> {
    if say.text.trim().is_empty() && say.files.is_empty() {
        return refuse(400, "empty_message", "The message is empty.");
    }
    if say.text.len() > TEXT_LIMIT {
        return refuse(413, "message_too_long", "The message is too long.");
    }
    if say.files.len() > MAX_MESSAGE_FILES {
        return refuse(400, "too_many_files", "A message takes at most 16 files.");
    }
    let mut found = Vec::new();
    let mut size = 0;
    for id in &say.files {
        let usable = |file: &File| file.id == *id && file.session == session && !file.sent;
        let Some(index) = files.iter().position(usable).filter(|index| !found.contains(index)) else {
            return refuse(404, "file_not_found", "The relay does not have this file for this session.");
        };
        size += files[index].bytes.len();
        found.push(index);
    }
    if size > MAX_MESSAGE_BYTES {
        return refuse(413, "files_too_large", "The files of a message take at most 5 MB.");
    }
    Ok(found)
}

fn wire_file(file: &File, position: usize) -> Value {
    let mut wire = json!({
        "file_uuid": file.id,
        "file_name": file.name,
        "file_size": file.bytes.len(),
        "is_image": file.is_image,
        "position": position,
    });
    // The session shows an image to the model only when it has no digest.
    if !file.is_image {
        let digest = ring::digest::digest(&ring::digest::SHA256, &file.bytes);
        wire["sha256"] = json!(digest.as_ref().iter().map(|byte| format!("{byte:02x}")).collect::<String>());
    }
    wire
}

/// The answer in the words of the bridge protocol. The tool name and the input
/// come from the request that waits, never from the client.
fn decision(approval: &Approval, answer: Answer) -> Result<Value, Refusal> {
    if !answer.allow {
        let message = answer.message.unwrap_or_default();
        return Ok(json!({"behavior": "deny", "message": events::cut(&message, TEXT_LIMIT).0, "toolName": approval.tool}));
    }
    let mut response = json!({"behavior": "allow", "toolName": approval.tool});
    match (approval.kind, answer.answers) {
        ("question", Some(answers)) => {
            let mut input = approval.input.clone();
            input["answers"] = question_answers(&approval.input, &answers)?;
            response["updatedInput"] = input;
        }
        ("question", None) => return refuse(400, "answers_missing", "Answer each question."),
        (_, Some(_)) => return refuse(400, "answers_not_allowed", "Only a question takes answers."),
        (_, None) => {}
    }
    if answer.for_session {
        if approval.session_rules.is_empty() {
            return refuse(400, "session_rule_not_allowed", "This request can only be allowed once.");
        }
        response["updatedPermissions"] = json!(approval.session_rules);
    }
    Ok(response)
}

fn question_answers(input: &Value, answers: &Map<String, Value>) -> Result<Value, Refusal> {
    let questions: Vec<&str> = input.array_at("questions").into_iter().flatten().filter_map(|question| question.str_at("question")).collect();
    if answers.keys().any(|key| !questions.contains(&key.as_str())) {
        return refuse(400, "unknown_question", "An answer names a question that was not asked.");
    }
    let mut read = Map::new();
    for question in questions {
        let Some(answer) = answers.get(question).and_then(answer_text) else {
            return refuse(400, "answers_missing", "Answer each question.");
        };
        read.insert(question.to_string(), json!(answer));
    }
    Ok(Value::Object(read))
}

/// One answer: a text, or the labels that the person picked.
fn answer_text(answer: &Value) -> Option<String> {
    let text = match answer {
        Value::String(text) => text.clone(),
        Value::Array(labels) => labels.iter().map(Value::as_str).collect::<Option<Vec<_>>>()?.join(", "),
        _ => return None,
    };
    (!text.trim().is_empty() && text.len() <= TEXT_LIMIT).then_some(text)
}

#[cfg(test)]
#[path = "state_tests.rs"]
mod tests;
