pub mod connection;
pub mod initialize;
pub mod host;
pub mod idle_exit;
pub mod launch;
pub mod mcp;
pub mod queries;
pub mod reader;
pub mod session;
pub mod transport;
pub mod turn_deny;

use crate::util::ValueExt;
use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::path::Path;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex};

use serde_json::{Map, Value};
use tokio::sync::{oneshot, Notify};
use tokio_util::sync::CancellationToken;

use crate::api::Message;
use crate::tools::Runtime;
pub use transport::HostError;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ControlError {
    pub message: String,
    pub code: Option<String>,
    pub envelope: Map<String, Value>,
}

impl ControlError {
    pub fn new(message: impl Into<String>) -> Self {
        Self { message: message.into(), code: None, envelope: Map::new() }
    }

    pub fn coded(message: impl Into<String>, code: impl Into<String>) -> Self {
        Self { message: message.into(), code: Some(code.into()), envelope: Map::new() }
    }

    pub fn with_envelope(mut self, key: &str, value: Value) -> Self {
        self.envelope.insert(key.to_string(), value);
        self
    }

    pub fn unsupported(subtype: &str) -> Self {
        Self::coded(format!("Unsupported control request subtype: {subtype}"), "unsupported_request")
    }
}

impl From<String> for ControlError {
    fn from(message: String) -> Self {
        Self::new(message)
    }
}

impl From<&str> for ControlError {
    fn from(message: &str) -> Self {
        Self::new(message)
    }
}

impl std::fmt::Display for ControlError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

#[derive(Debug, Clone, Default)]
pub struct Reply {
    pub response: Option<Value>,
    pub envelope: Map<String, Value>,
    pub after: Vec<Value>,
}

impl Reply {
    pub fn ack() -> Self {
        Self::default()
    }

    pub fn body(response: Value) -> Self {
        Self { response: Some(response), envelope: Map::new(), after: Vec::new() }
    }

    pub fn with_after(mut self, frame: Value) -> Self {
        self.after.push(frame);
        self
    }

    pub fn with_envelope(mut self, key: &str, value: Value) -> Self {
        self.envelope.insert(key.to_string(), value);
        self
    }
}

pub type Request = Map<String, Value>;
pub type HandlerResult = Result<Reply, ControlError>;
pub type HandlerFuture = Pin<Box<dyn Future<Output = HandlerResult> + Send>>;
pub type Handler = fn(Ctx, Request) -> HandlerFuture;

#[derive(Clone, Copy)]
pub enum Mode {
    Ordered,
    Detached,
    DetachedIf(fn(&Request) -> bool),
}

impl Mode {
    fn detached(self, request: &Request) -> bool {
        match self {
            Mode::Ordered => false,
            Mode::Detached => true,
            Mode::DetachedIf(decide) => decide(request),
        }
    }
}

pub type Registration = (&'static str, Handler, Mode);

#[macro_export]
macro_rules! handler {
    ($f:path) => {{
        fn wrapped(ctx: $crate::sdk_control::Ctx, request: $crate::sdk_control::Request) -> $crate::sdk_control::HandlerFuture {
            Box::pin($f(ctx, request))
        }
        wrapped as $crate::sdk_control::Handler
    }};
}

#[derive(Clone)]
pub struct Ctx {
    pub rt: Arc<Runtime>,
    pub session: SessionHandle,
    pub request_id: String,
    pub cancel: CancellationToken,
}

impl Ctx {
    pub async fn request_host(&self, request: Map<String, Value>) -> Result<Value, HostError> {
        transport::request_host(request, Some(&self.cancel)).await
    }

    pub fn emit(&self, frame: &Value) {
        transport::write_frame(frame);
    }
}

pub struct LoopState<'a> {
    pub rt: &'a Arc<Runtime>,
    pub messages: &'a mut Vec<Message>,
    pub opts: &'a mut crate::agent::RunOptions,
    pub cwd: &'a Path,
    pub session_id: &'a str,
}

type Job = Box<dyn FnOnce(&mut LoopState<'_>) + Send>;

#[derive(Default)]
struct SessionShared {
    jobs: Mutex<VecDeque<Job>>,
    reply_title: Mutex<Option<oneshot::Sender<String>>>,
    wake: Notify,
    turn_running: AtomicBool,
    loop_ended: AtomicBool,
}

#[derive(Clone, Default)]
pub struct SessionHandle {
    shared: Arc<SessionShared>,
}

impl SessionHandle {
    pub async fn with_loop<R: Send + 'static>(
        &self,
        f: impl FnOnce(&mut LoopState<'_>) -> R + Send + 'static,
    ) -> Result<R, ControlError> {
        let (tx, rx) = oneshot::channel();
        {
            let mut jobs = self.shared.jobs.lock().unwrap();
            if self.shared.loop_ended.load(Ordering::SeqCst) {
                return Err(ControlError::new("Session ended"));
            }
            jobs.push_back(Box::new(move |state| {
                let _ = tx.send(f(state));
            }));
        }
        self.shared.wake.notify_waiters();
        self.shared.wake.notify_one();
        rx.await.map_err(|_| ControlError::new("Session ended"))
    }

    pub fn turn_running(&self) -> bool {
        self.shared.turn_running.load(Ordering::SeqCst)
    }

    fn next_reply(&self) -> oneshot::Receiver<String> {
        let (tx, rx) = oneshot::channel();
        // A newer request supersedes the previous one, which answers null.
        *self.shared.reply_title.lock().unwrap() = Some(tx);
        rx
    }

    pub(crate) fn settle_reply_title(&self, messages: &[Message]) {
        let pending = self.shared.reply_title.lock().unwrap().take();
        if let Some(tx) = pending {
            if !tx.is_closed() {
                let _ = tx.send(crate::peer::idle::last_turn_text(messages));
            }
        }
    }

    pub fn set_turn_running(&self, running: bool) {
        self.shared.turn_running.store(running, Ordering::SeqCst);
    }

    pub async fn jobs_ready(&self) {
        loop {
            let notified = self.shared.wake.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if !self.shared.jobs.lock().unwrap().is_empty() {
                return;
            }
            notified.await;
        }
    }

    pub fn run_jobs(&self, state: &mut LoopState<'_>) {
        loop {
            let job = self.shared.jobs.lock().unwrap().pop_front();
            match job {
                Some(job) => job(state),
                None => break,
            }
        }
    }

    pub fn end_loop(&self) {
        let mut jobs = self.shared.jobs.lock().unwrap();
        self.shared.loop_ended.store(true, Ordering::SeqCst);
        jobs.clear();
    }
}

static REGISTRY: LazyLock<HashMap<&'static str, (Handler, Mode)>> = LazyLock::new(|| {
    let mut map = HashMap::new();
    let families = [
        initialize::handlers(),
        session::handlers(),
        host::handlers(),
        mcp::handlers(),
        queries::handlers(),
    ];
    for (subtype, handler, mode) in families.into_iter().flatten() {
        assert!(map.insert(subtype, (handler, mode)).is_none(), "duplicate control subtype {subtype}");
    }
    map
});

pub fn registry() -> &'static HashMap<&'static str, (Handler, Mode)> {
    &REGISTRY
}

pub enum InboundFrame {
    User(crate::transcript::InputContent, Option<String>, Option<Vec<String>>),
    Request { id: String, request: Request },
    Response(Value),
    Cancel(String),
    KeepAlive,
    QueuedNotification,
    Ignored,
}

pub struct Dispatcher {
    rt: Arc<Runtime>,
    session: SessionHandle,
    detached: tokio::task::JoinSet<()>,
}

impl Dispatcher {
    pub fn new(rt: Arc<Runtime>, session: SessionHandle) -> Self {
        Self { rt, session, detached: tokio::task::JoinSet::new() }
    }

    pub async fn dispatch(&mut self, id: String, request: Request, cancel: CancellationToken) {
        // `String(te.request.subtype)`: an absent subtype reads `undefined`.
        let subtype = request.str_at("subtype").unwrap_or("undefined").to_string();
        if let Some(refusal) = crate::spare::SPARE.gate(&id, &subtype, &request) {
            transport::end_serving(&id);
            transport::respond(&id, Err(refusal));
            return;
        }
        let flag_settings = subtype == "apply_flag_settings";
        let Some(&(handler, mode)) = registry().get(subtype.as_str()) else {
            transport::end_serving(&id);
            transport::respond(&id, Err(ControlError::unsupported(&subtype)));
            return;
        };
        let detached = mode.detached(&request);
        let ctx = Ctx { rt: self.rt.clone(), session: self.session.clone(), request_id: id.clone(), cancel };
        // A model switch counts as pending from its dispatch, so a request that
        // queues behind it sees it.
        let switching = session::switching(&subtype);
        // Register next-reply listeners before ingesting another frame.
        let pending = handler(ctx, request);
        let run = async move {
            let _switching = switching;
            // A panicking handler is an error response, not a dead reader.
            let result = match tokio::spawn(pending).await {
                Ok(result) => result,
                Err(_) => Err(ControlError::coded("Control request handler failed", "internal_error")),
            };
            if flag_settings {
                crate::spare::SPARE.flags_answered(&id, result.as_ref().err().map(|error| error.message.clone()));
            }
            transport::end_serving(&id);
            transport::respond(&id, result);
        };
        if detached {
            self.detached.spawn(run);
        } else {
            run.await;
        }
    }

    pub async fn finish(&mut self, limit: std::time::Duration) {
        self.session.shared.reply_title.lock().unwrap().take();
        let _ = tokio::time::timeout(limit, async { while self.detached.join_next().await.is_some() {} }).await;
        self.detached.abort_all();
    }
}

pub fn cancel(request_id: &str) -> bool {
    transport::cancel_serving(request_id)
}
