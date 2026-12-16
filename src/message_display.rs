use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::hooks::{HookEvent, HookRecord};
use crate::tools::Runtime;

const FLUSH_GAP: Duration = Duration::from_millis(100);
const MAX_IN_FLIGHT: usize = 3;

pub fn active(rt: &Runtime) -> bool {
    rt.hooks.has(HookEvent::MessageDisplay)
}

pub fn new_id() -> String {
    uuid::Uuid::new_v4().to_string()
}

pub async fn run(rt: &Runtime, turn_id: &str, message_id: &str, index: u64, last: bool, delta: &str) -> (Option<String>, Vec<HookRecord>) {
    let mut payload = crate::notify::session_fields(rt);
    payload.insert("hook_event_name".into(), json!("MessageDisplay"));
    payload.insert("turn_id".into(), json!(turn_id));
    payload.insert("message_id".into(), json!(message_id));
    payload.insert("index".into(), json!(index));
    payload.insert("final".into(), json!(last));
    payload.insert("delta".into(), json!(delta));
    let run = rt.hooks.run_event(HookEvent::MessageDisplay, None, &format!("{message_id}-{index}"), &Value::Object(payload)).await;
    (run.display_content, run.records)
}

pub async fn completed(rt: &Runtime, turn_id: &str, text: &str) -> (Option<String>, Vec<HookRecord>) {
    if text.is_empty() || !active(rt) {
        return (None, Vec::new());
    }
    run(rt, turn_id, &new_id(), 0, true, text).await
}

#[derive(Default)]
struct Returns {
    in_flight: usize,
    done: BTreeMap<u64, String>,
}

struct Message {
    turn_id: String,
    message_id: String,
    item: Option<usize>,
    raw: String,
    flushed: usize,
    index: u64,
    shown: u64,
    output: String,
    last_flush: Option<Instant>,
    finalized: bool,
    final_dispatched: bool,
    returns: Arc<parking_lot::Mutex<Returns>>,
    tasks: Vec<tokio::task::JoinHandle<()>>,
}

impl Message {
    fn abandon(self) {
        for task in self.tasks {
            task.abort();
        }
    }

    fn pump(&mut self, rt: &Arc<Runtime>) {
        if self.final_dispatched || self.returns.lock().in_flight >= MAX_IN_FLIGHT {
            return;
        }
        let last = self.finalized;
        let end = if last { self.raw.len() } else { self.raw.rfind('\n').map_or(0, |at| at + 1) };
        if !last && (end <= self.flushed || self.last_flush.is_some_and(|at| at.elapsed() < FLUSH_GAP)) {
            return;
        }
        let chunk = self.raw[self.flushed..end].to_string();
        self.final_dispatched = last;
        self.flushed = end;
        self.last_flush = Some(Instant::now());
        let index = self.index;
        self.index += 1;
        self.returns.lock().in_flight += 1;
        let (rt, returns, turn_id, message_id) = (rt.clone(), self.returns.clone(), self.turn_id.clone(), self.message_id.clone());
        self.tasks.push(tokio::spawn(async move {
            let (shown, _) = run(&rt, &turn_id, &message_id, index, last, &chunk).await;
            let mut returns = returns.lock();
            returns.in_flight -= 1;
            returns.done.insert(index, shown.unwrap_or(chunk));
        }));
    }

    fn collect(&mut self) -> Option<String> {
        let mut returns = self.returns.lock();
        let mut grew = false;
        while let Some(output) = returns.done.remove(&self.shown) {
            self.output.push_str(&output);
            self.shown += 1;
            grew = true;
        }
        grew.then(|| self.output.clone())
    }

    fn settled(&self) -> bool {
        self.final_dispatched && self.shown == self.index
    }
}

#[derive(Default)]
pub struct Stream {
    turn_id: Option<String>,
    current: Option<Message>,
    draining: Vec<Message>,
}

impl Stream {
    pub fn new_turn(&mut self) {
        if let Some(message) = self.current.take() {
            message.abandon();
        }
        self.turn_id = None;
    }

    pub fn begin(&mut self, rt: &Runtime) {
        if let Some(message) = self.current.take() {
            message.abandon();
        }
        if !active(rt) {
            return;
        }
        self.turn_id.get_or_insert_with(new_id);
        self.current = Some(Message {
            turn_id: self.turn_id.as_ref().unwrap().clone(),
            message_id: new_id(),
            item: None,
            raw: String::new(),
            flushed: 0,
            index: 0,
            shown: 0,
            output: String::new(),
            last_flush: None,
            finalized: false,
            final_dispatched: false,
            returns: Arc::default(),
            tasks: Vec::new(),
        });
    }

    pub fn holds(&self) -> bool {
        self.current.is_some()
    }

    pub fn item(&self) -> Option<usize> {
        self.current.as_ref().and_then(|message| message.item)
    }

    pub fn bind(&mut self, item: usize) {
        if let Some(message) = self.current.as_mut() {
            message.item = Some(item);
        }
    }

    pub fn delta(&mut self, rt: &Arc<Runtime>, text: &str) {
        let Some(message) = self.current.as_mut() else { return };
        message.raw.push_str(text);
        message.pump(rt);
    }

    pub fn finalize(&mut self, rt: &Arc<Runtime>) {
        let Some(mut message) = self.current.take() else { return };
        if message.raw.is_empty() && message.index == 0 {
            return;
        }
        message.finalized = true;
        message.pump(rt);
        self.draining.push(message);
    }

    pub fn poll(&mut self, rt: &Arc<Runtime>) -> Vec<(usize, String)> {
        let mut grown = Vec::new();
        for message in self.current.iter_mut().chain(self.draining.iter_mut()) {
            message.pump(rt);
            if let (Some(output), Some(item)) = (message.collect(), message.item) {
                grown.push((item, output));
            }
        }
        self.draining.retain(|message| !message.settled());
        grown
    }
}
