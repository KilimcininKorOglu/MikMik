use std::collections::HashSet;
use std::io::{Read, Write};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use super::check::log;
use super::js::Js;
use super::store::Backend;

const NOTICE: &str = "[This Claude apps gateway is in load-test mode. This is a canned reply and your request was not sent to a model. If you did not expect this, tell your gateway administrator.] ";
const MODEL: &str = "load-test";
const TOKENS_PER_DELTA: f64 = 3.0;
const FILLER: &str = "load test   ";
const TICK_MS: u64 = 20;
const PIECE: usize = 65536;
const RECEIPT_WRITES: usize = 32;
const WINDOW_MS: f64 = 1e4;

fn deltas(tokens: f64) -> usize {
    (tokens / TOKENS_PER_DELTA).ceil().max(1.0) as usize
}

fn count(n: u64, one: &str, many: Option<&str>) -> String {
    let many = many.map(str::to_string).unwrap_or_else(|| format!("{one}s"));
    format!("{n} {}", if n == 1 { one } else { many.as_str() })
}

fn fixed1(value: f64) -> String {
    format!("{:.1}", (value * 10.0).round() / 10.0)
}

fn round(value: f64) -> String {
    super::js::number((value + 0.5).floor())
}

fn faults(checks: u64, writes: u64) -> String {
    format!("{} failed, {} failed", count(checks, "spend check", None), count(writes, "spend write", None))
}

fn events(tokens: f64) -> Vec<Value> {
    let usage = json!({"input_tokens": 0, "output_tokens": 0});
    let mut out = vec![
        json!({"type": "message_start", "message": {"id": "msg_loadtest", "type": "message", "role": "assistant", "model": MODEL, "content": [], "stop_reason": null, "stop_sequence": null, "usage": usage}}),
        json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
    ];
    for index in 0..deltas(tokens) {
        out.push(json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": if index == 0 { NOTICE } else { FILLER }}}));
    }
    out.push(json!({"type": "content_block_stop", "index": 0}));
    out.push(json!({"type": "message_delta", "delta": {"stop_reason": "end_turn", "stop_sequence": null}, "usage": {"output_tokens": 0}}));
    out.push(json!({"type": "message_stop"}));
    out
}

fn chunk_frame(payload: &[u8]) -> Vec<u8> {
    let mut head = Vec::new();
    for (name, value) in [(":message-type", "event"), (":event-type", "chunk"), (":content-type", "application/json")] {
        head.push(name.len() as u8);
        head.extend_from_slice(name.as_bytes());
        head.push(7);
        head.extend_from_slice(&(value.len() as u16).to_be_bytes());
        head.extend_from_slice(value.as_bytes());
    }
    let total = 12 + head.len() + payload.len() + 4;
    let mut frame = Vec::with_capacity(total);
    frame.extend_from_slice(&(total as u32).to_be_bytes());
    frame.extend_from_slice(&(head.len() as u32).to_be_bytes());
    let prelude = crc32(&frame);
    frame.extend_from_slice(&prelude.to_be_bytes());
    frame.extend_from_slice(&head);
    frame.extend_from_slice(payload);
    let message = crc32(&frame);
    frame.extend_from_slice(&message.to_be_bytes());
    frame
}

fn crc32(data: &[u8]) -> u32 {
    let mut crc = flate2::Crc::new();
    crc.update(data);
    crc.sum()
}

fn depth(text: &[u8], from: usize, to: usize) -> i64 {
    let mut level = 0;
    let mut quoted = false;
    let mut at = from;
    while at < to {
        let byte = text[at];
        if quoted {
            if byte == b'\\' {
                at += 1;
            } else if byte == b'"' {
                quoted = false;
            }
        } else if byte == b'"' {
            quoted = true;
        } else if byte == b'{' || byte == b'[' {
            level += 1;
        } else if byte == b'}' || byte == b']' {
            level -= 1;
        }
        at += 1;
    }
    level
}

fn asks_for_stream(body: &[u8]) -> bool {
    static STREAM: std::sync::LazyLock<regex::bytes::Regex> = std::sync::LazyLock::new(|| regex::bytes::Regex::new(r#""stream"\s*:\s*true"#).expect("static regex"));
    STREAM.find_iter(body).any(|found| {
        let after = found.end();
        if found.start() < body.len() - after {
            depth(body, 0, found.start()) == 1
        } else {
            depth(body, after, body.len()) == -1
        }
    })
}

struct Kernel {
    devices: Option<Mutex<(std::fs::File, std::fs::File, Vec<u8>)>>,
    failed: std::sync::atomic::AtomicBool,
}

impl Kernel {
    fn open() -> Kernel {
        let opened = (|| -> std::io::Result<(std::fs::File, std::fs::File)> {
            let null = std::fs::OpenOptions::new().read(true).write(true).open("/dev/null")?;
            let zero = std::fs::File::open("/dev/zero")?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::FileTypeExt;
                if ![&null, &zero].iter().all(|file| file.metadata().is_ok_and(|meta| meta.file_type().is_char_device())) {
                    return Err(std::io::Error::other("not a character device"));
                }
            }
            Ok((null, zero))
        })();
        match opened {
            Ok((null, zero)) => Kernel { devices: Some(Mutex::new((null, zero, vec![0; PIECE]))), failed: Default::default() },
            Err(_) => {
                log("warn", "load_test_mode: this host has no /dev/null or /dev/zero, so CPU per replica will read about a quarter to a third lower than in production. The load test still runs.");
                Kernel { devices: None, failed: Default::default() }
            }
        }
    }

    fn cost(&self, bytes: &[u8]) {
        let Some(devices) = &self.devices else { return };
        if self.failed.load(std::sync::atomic::Ordering::SeqCst) {
            return;
        }
        let mut guard = devices.lock().unwrap();
        let (null, zero, buffer) = &mut *guard;
        let size = bytes.len().min(buffer.len());
        let outcome = null.write(bytes).and_then(|_| zero.read(&mut buffer[..size]));
        if let Err(error) = outcome {
            self.failed.store(true, std::sync::atomic::Ordering::SeqCst);
            log("warn", &format!("load_test_mode: simulating a connection's kernel work failed ({error}), so it stops here and CPU per replica will read lower than in production. The load test still runs."));
        }
    }

    fn send(&self, body: &[u8]) {
        if self.devices.is_none() {
            return;
        }
        for piece in body.chunks(PIECE) {
            self.cost(piece);
        }
    }

    fn receive(&self, bytes: &[u8]) {
        let Some(devices) = &self.devices else { return };
        self.cost(bytes);
        for _ in 0..RECEIPT_WRITES {
            if self.failed.load(std::sync::atomic::Ordering::SeqCst) {
                return;
            }
            if devices.lock().unwrap().0.write(&bytes[..bytes.len().min(1)]).is_err() {
                self.failed.store(true, std::sync::atomic::Ordering::SeqCst);
            }
        }
    }
}

#[derive(Clone, Copy, Default)]
struct Totals {
    since: f64,
    last_busy_at: f64,
    arrivals: u64,
    bodies: u64,
    finished: u64,
    hung_up: u64,
    check_faults: u64,
    write_faults: u64,
    peak_arrivals_per_s: f64,
    peak_open: u64,
    worst_late_ms: f64,
}

#[derive(Default)]
struct State {
    closed: bool,
    ticking: bool,
    window_start: f64,
    arrived: u64,
    bodies: u64,
    body_bytes: f64,
    developers: HashSet<String>,
    finished: u64,
    hung_up: u64,
    check_faults: u64,
    write_faults: u64,
    late_sum: f64,
    late_worst: f64,
    open: u64,
    totals: Totals,
}

pub struct LoadTest {
    reply_seconds: f64,
    sse: Arc<Vec<Vec<u8>>>,
    eventstream: Arc<Vec<Vec<u8>>>,
    json: Vec<u8>,
    kernel: Kernel,
    base: Instant,
    window_ms: f64,
    state: Mutex<State>,
    me: Weak<LoadTest>,
}

pub async fn start(config: &Js, store: &dyn Backend) -> Result<Arc<LoadTest>, String> {
    if store.real_spend().await.map_err(|error| error.message)? {
        return Err("load_test_mode is on, but the database at store.postgres_url already holds real spend (a spend row above 0 cents). A load test writes made-up developers into it, so it must not share a database with real developers. Point store.postgres_url at its own empty database.".into());
    }
    Ok(LoadTest::new(config, WINDOW_MS))
}

impl LoadTest {
    fn new(config: &Js, window_ms: f64) -> Arc<LoadTest> {
        let tokens = config.get("reply_tokens").as_num().unwrap_or(750.0);
        let reply_seconds = config.get("reply_seconds").as_num().unwrap_or(9.5);
        let events = events(tokens);
        let eventstream = events.iter().map(|event| {
            let encoded = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, event.to_string());
            chunk_frame(json!({"bytes": encoded}).to_string().as_bytes())
        });
        let sse = events.iter().map(|event| format!("event: {}\ndata: {event}\n\n", event["type"].as_str().unwrap_or_default()).into_bytes());
        let text = format!("{NOTICE}{}", FILLER.repeat(deltas(tokens).saturating_sub(1)));
        let json = json!({"id": "msg_loadtest", "type": "message", "role": "assistant", "model": MODEL, "content": [{"type": "text", "text": text}], "stop_reason": "end_turn", "stop_sequence": null, "usage": {"input_tokens": 0, "output_tokens": 0}});
        Arc::new_cyclic(|me| LoadTest {
            reply_seconds,
            sse: Arc::new(sse.collect()),
            eventstream: Arc::new(eventstream.collect()),
            json: json.to_string().into_bytes(),
            kernel: Kernel::open(),
            base: Instant::now(),
            window_ms,
            state: Mutex::new(State::default()),
            me: me.clone(),
        })
    }

    fn now(&self) -> f64 {
        self.base.elapsed().as_secs_f64() * 1000.0
    }

    fn wake(&self, state: &mut State, at: f64) {
        if state.closed {
            return;
        }
        if !state.ticking {
            state.window_start = at;
            state.ticking = true;
            let me = self.me.clone();
            tokio::spawn(async move {
                loop {
                    tokio::time::sleep(Duration::from_millis(TICK_MS)).await;
                    let Some(test) = me.upgrade() else { return };
                    if !test.tick() {
                        return;
                    }
                }
            });
        }
        if state.totals.since == 0.0 {
            state.totals.since = at;
        }
    }

    fn tick(&self) -> bool {
        let at = self.now();
        let mut state = self.state.lock().unwrap();
        if state.closed || !state.ticking {
            return false;
        }
        if at - state.window_start >= self.window_ms && !self.window(&mut state, at) {
            self.summary(&mut state);
            state.ticking = false;
            return false;
        }
        true
    }

    fn window(&self, state: &mut State, at: f64) -> bool {
        let seconds = ((at - state.window_start) / 1000.0).max(1.0);
        let busy = state.arrived + state.finished + state.hung_up + state.check_faults + state.write_faults + state.open > 0;
        if busy {
            let mut line = format!("load test, last {} s: {} requests/s arrived", round(seconds), fixed1(state.arrived as f64 / seconds));
            if state.bodies > 0 {
                let kilobytes = state.body_bytes / state.bodies as f64 / 1000.0;
                line.push_str(&format!(
                    ", {}/s with their body read (mean body {} KB, from {})",
                    fixed1(state.bodies as f64 / seconds),
                    if kilobytes < 10.0 { fixed1(kilobytes) } else { round(kilobytes) },
                    count(state.developers.len() as u64, "developer", None)
                ));
            }
            line.push_str(&format!(
                ", {} replies/s finished, {} open now, {} hung up early, {}",
                fixed1(state.finished as f64 / seconds),
                count(state.open, "reply", Some("replies")),
                count(state.hung_up, "client", None),
                faults(state.check_faults, state.write_faults)
            ));
            if state.finished > 0 {
                line.push_str(&format!("; replies ended {} ms past reply_seconds on average (worst {} ms)", round(state.late_sum / state.finished as f64), round(state.late_worst)));
            }
            log("info", &line);
            state.totals.last_busy_at = at;
        }
        let totals = &mut state.totals;
        totals.arrivals += state.arrived;
        totals.bodies += state.bodies;
        totals.finished += state.finished;
        totals.hung_up += state.hung_up;
        totals.check_faults += state.check_faults;
        totals.write_faults += state.write_faults;
        totals.peak_arrivals_per_s = totals.peak_arrivals_per_s.max(state.arrived as f64 / seconds);
        totals.worst_late_ms = totals.worst_late_ms.max(state.late_worst);
        state.window_start = at;
        state.arrived = 0;
        state.bodies = 0;
        state.body_bytes = 0.0;
        state.developers.clear();
        state.finished = 0;
        state.hung_up = 0;
        state.check_faults = 0;
        state.write_faults = 0;
        state.late_sum = 0.0;
        state.late_worst = 0.0;
        busy
    }

    fn summary(&self, state: &mut State) {
        if state.closed {
            return;
        }
        let totals = state.totals;
        if totals.arrivals + totals.finished + totals.hung_up + totals.check_faults + totals.write_faults > 0 {
            let refused = totals.arrivals.saturating_sub(totals.bodies);
            let mut line = format!(
                "load test summary, over {} s: {} arrived{}, {} finished, {} hung up early, {}. Peaks: {} requests/s in the busiest window, {} open at once.",
                super::js::number((((totals.last_busy_at - totals.since) / 1000.0) + 0.5).floor().max(1.0)),
                count(totals.arrivals, "request", None),
                if refused > 0 { format!(" ({refused} refused before their body was read)") } else { String::new() },
                count(totals.finished, "reply", Some("replies")),
                count(totals.hung_up, "client", None),
                faults(totals.check_faults, totals.write_faults),
                fixed1(totals.peak_arrivals_per_s),
                count(totals.peak_open, "reply", Some("replies"))
            );
            if state.open > 0 {
                line.push_str(&format!(" {} still open.", count(state.open, "reply", Some("replies"))));
            }
            if totals.finished > 0 {
                line.push_str(&format!(" The worst reply ended {} ms past reply_seconds.", round(totals.worst_late_ms)));
            }
            log("info", &line);
        }
        state.totals = Totals::default();
    }

    pub fn arrived(&self) {
        let at = self.now();
        let mut state = self.state.lock().unwrap();
        if state.closed {
            return;
        }
        self.wake(&mut state, at);
        state.arrived += 1;
    }

    pub fn body_read(&self, bytes: usize, sub: &str) {
        let mut state = self.state.lock().unwrap();
        if state.closed {
            return;
        }
        state.bodies += 1;
        state.body_bytes += bytes as f64;
        state.developers.insert(sub.to_string());
    }

    pub fn spend_fault(&self, kind: &str) {
        let at = self.now();
        let mut state = self.state.lock().unwrap();
        if state.closed {
            return;
        }
        self.wake(&mut state, at);
        if kind == "check" {
            state.check_faults += 1;
        } else {
            state.write_faults += 1;
        }
    }

    pub fn close(&self) {
        let at = self.now();
        let mut state = self.state.lock().unwrap();
        if state.closed {
            return;
        }
        self.window(&mut state, at);
        self.summary(&mut state);
        state.closed = true;
        state.ticking = false;
    }

    fn finished(&self, late: f64) {
        let at = self.now();
        let mut state = self.state.lock().unwrap();
        if state.closed {
            return;
        }
        self.wake(&mut state, at);
        state.finished += 1;
        state.late_sum += late;
        state.late_worst = state.late_worst.max(late);
    }

    fn hung_up(&self) {
        let mut state = self.state.lock().unwrap();
        if !state.closed {
            state.hung_up += 1;
        }
    }

    pub fn fetch(&self, url: &str, body: &[u8]) -> reqwest::Response {
        self.kernel.send(body);
        let path = reqwest::Url::parse(url).map(|url| url.path().to_string()).unwrap_or_default();
        if path.ends_with("/count_tokens") || path.contains("count-tokens") {
            return answer("application/json;charset=utf-8", reqwest::Body::from(json!({"input_tokens": 0}).to_string()));
        }
        if path.ends_with("/invoke-with-response-stream") {
            return self.paced(self.eventstream.clone(), "application/vnd.amazon.eventstream");
        }
        let whole = path.ends_with("/invoke") || path.ends_with(":rawPredict");
        if path.ends_with(":streamRawPredict") || !whole && asks_for_stream(body) {
            return self.paced(self.sse.clone(), "text/event-stream");
        }
        self.kernel.receive(&self.json);
        self.finished(0.0);
        answer("application/json", reqwest::Body::from(self.json.clone()))
    }

    fn paced(&self, frames: Arc<Vec<Vec<u8>>>, content_type: &'static str) -> reqwest::Response {
        let spread = self.reply_seconds * 1000.0;
        if spread == 0.0 {
            let whole = frames.concat();
            self.kernel.receive(&whole);
            self.finished(0.0);
            return answer(content_type, reqwest::Body::from(whole));
        }
        let test = self.me.upgrade().expect("a running load test");
        let started = self.now();
        {
            let mut state = self.state.lock().unwrap();
            state.open += 1;
            if !state.closed {
                state.totals.peak_open = state.totals.peak_open.max(state.open);
            }
            self.wake(&mut state, started);
        }
        let reply = Reply { test, frames, sent: 0, started, spread, ready: std::collections::VecDeque::new(), done: false };
        let first = Duration::from_millis((spread / reply.frames.len() as f64).ceil() as u64);
        let stream = futures_util::stream::unfold((reply, Some(first)), |(mut reply, mut wait)| async move {
            loop {
                if let Some(frame) = reply.ready.pop_front() {
                    return Some((Ok::<Vec<u8>, std::io::Error>(frame), (reply, wait)));
                }
                if reply.done {
                    return None;
                }
                if let Some(delay) = wait.take() {
                    tokio::time::sleep(delay).await;
                }
                wait = reply.step();
            }
        });
        answer(content_type, reqwest::Body::wrap_stream(stream))
    }
}

struct Reply {
    test: Arc<LoadTest>,
    frames: Arc<Vec<Vec<u8>>>,
    sent: usize,
    started: f64,
    spread: f64,
    ready: std::collections::VecDeque<Vec<u8>>,
    done: bool,
}

impl Reply {
    fn step(&mut self) -> Option<Duration> {
        let total = self.frames.len();
        let now = self.test.now();
        let due = ((now - self.started) / self.spread * total as f64).floor().max(0.0) as usize;
        let upto = (self.sent + 1).max(due.min(total));
        while self.sent < upto {
            let frame = self.frames[self.sent].clone();
            self.sent += 1;
            self.test.kernel.receive(&frame);
            self.ready.push_back(frame);
        }
        if self.sent == total {
            self.done = true;
            self.test.state.lock().unwrap().open -= 1;
            self.test.finished((now - self.started - self.spread).max(0.0));
            return None;
        }
        let next = self.started + (self.sent + 1) as f64 * self.spread / total as f64;
        Some(Duration::from_millis((next - self.test.now()).max(0.0).ceil() as u64))
    }
}

impl Drop for Reply {
    fn drop(&mut self) {
        if !self.done {
            self.test.state.lock().unwrap().open -= 1;
            self.test.hung_up();
        }
    }
}

fn answer(content_type: &str, body: reqwest::Body) -> reqwest::Response {
    let response = http::Response::builder().status(200).header("content-type", content_type).body(body).expect("static response parts");
    reqwest::Response::from(response)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stream_flag_counts_only_at_the_top_level_of_the_body() {
        assert!(asks_for_stream(br#"{"model":"m","stream":true,"messages":[]}"#));
        assert!(asks_for_stream(br#"{"messages":[{"content":"x"}],"stream" : true}"#));
        assert!(!asks_for_stream(br#"{"metadata":{"stream":true},"messages":[]}"#));
        assert!(!asks_for_stream(br#"{"messages":[{"content":"\"stream\":true"}]}"#));
    }

    #[test]
    fn canned_replies_answer_each_provider_path_in_its_own_shape() {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        rt.block_on(async {
            let test = LoadTest::new(&Js::from_value(&json!({"reply_tokens": 7, "reply_seconds": 0})), WINDOW_MS);
            let text = |response: reqwest::Response| async move {
                let kind = response.headers().get("content-type").unwrap().to_str().unwrap().to_string();
                (kind, response.bytes().await.unwrap().to_vec())
            };
            let (kind, body) = text(test.fetch("https://api.example.com/v1/messages", br#"{"model":"m"}"#)).await;
            assert_eq!(kind, "application/json");
            let reply: Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(reply["content"][0]["text"], format!("{NOTICE}{FILLER}{FILLER}"));
            assert_eq!(reply["usage"], json!({"input_tokens": 0, "output_tokens": 0}));
            let (_, counted) = text(test.fetch("https://x.example/v1/messages/count_tokens", b"{}")).await;
            assert_eq!(counted, br#"{"input_tokens":0}"#);
            let (kind, sse) = text(test.fetch("https://x.example/v1/messages", br#"{"stream":true}"#)).await;
            assert_eq!(kind, "text/event-stream");
            let sse = String::from_utf8(sse).unwrap();
            assert!(sse.starts_with("event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_loadtest\""), "{sse}");
            assert_eq!(sse.matches("event: content_block_delta\n").count(), 3);
            assert!(sse.ends_with("event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n"));
            let (kind, _) = text(test.fetch("https://aiplatform.example/v1/projects/p/locations/l/publishers/anthropic/models/m:streamRawPredict", b"{}")).await;
            assert_eq!(kind, "text/event-stream");
            let (kind, _) = text(test.fetch("https://aiplatform.example/v1/projects/p/locations/l/publishers/anthropic/models/m:rawPredict", br#"{"stream":true}"#)).await;
            assert_eq!(kind, "application/json");
            let (kind, frames) = text(test.fetch("https://bedrock-runtime.us-east-1.amazonaws.com/model/m/invoke-with-response-stream", b"{}")).await;
            assert_eq!(kind, "application/vnd.amazon.eventstream");
            let mut decoder = crate::api::eventstream::Decoder::default();
            let mut out = Vec::new();
            decoder.push(&frames, &mut out).unwrap();
            let out = String::from_utf8(out).unwrap();
            assert_eq!(out.matches("\"type\":\"content_block_delta\"").count(), 3, "{out}");
            assert_eq!(test.state.lock().unwrap().finished, 5);
        });
    }

    #[test]
    fn a_paced_reply_spreads_its_frames_and_a_client_that_leaves_is_counted() {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        rt.block_on(async {
            let test = LoadTest::new(&Js::from_value(&json!({"reply_tokens": 3, "reply_seconds": 0.3})), WINDOW_MS);
            let started = Instant::now();
            let whole = test.fetch("https://x.example/v1/messages", br#"{"stream":true}"#).bytes().await.unwrap();
            assert!(started.elapsed() >= Duration::from_millis(280), "{:?}", started.elapsed());
            assert_eq!(String::from_utf8_lossy(&whole).matches("event: ").count(), 6);
            {
                let state = test.state.lock().unwrap();
                assert_eq!((state.finished, state.open, state.totals.peak_open), (1, 0, 1));
            }
            let mut left = test.fetch("https://x.example/v1/messages", br#"{"stream":true}"#).bytes_stream();
            use futures_util::StreamExt;
            left.next().await.unwrap().unwrap();
            assert_eq!(test.state.lock().unwrap().open, 1);
            drop(left);
            let state = test.state.lock().unwrap();
            assert_eq!((state.hung_up, state.open), (1, 0));
        });
    }

    #[test]
    fn each_window_logs_its_activity_and_the_load_ends_with_a_summary() {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        rt.block_on(async {
            let test = LoadTest::new(&Js::from_value(&json!({"reply_tokens": 3, "reply_seconds": 0})), 100.0);
            test.arrived();
            test.body_read(2500, "dev+loadtest-1");
            test.arrived();
            test.spend_fault("write");
            let _ = test.fetch("https://x.example/v1/messages", b"{}");
            tokio::time::sleep(Duration::from_millis(400)).await;
            let lines = super::super::check::LINES.lock().unwrap().clone();
            let window = lines.iter().find(|line| line.contains("load test, last 1 s: 2.0 requests/s arrived")).unwrap_or_else(|| panic!("{lines:?}"));
            assert!(window.contains(", 1.0/s with their body read (mean body 2.5 KB, from 1 developer), 1.0 replies/s finished, 0 replies open now, 0 clients hung up early, 0 spend checks failed, 1 spend write failed; replies ended 0 ms past reply_seconds on average (worst 0 ms)"), "{window}");
            let summary = lines.iter().find(|line| line.contains("load test summary, over 1 s: 2 requests arrived (1 refused before their body was read), 1 reply finished, 0 clients hung up early, 0 spend checks failed, 1 spend write failed. Peaks: 2.0 requests/s in the busiest window, 0 replies open at once. The worst reply ended 0 ms past reply_seconds.")).is_some();
            assert!(summary, "{lines:?}");
            assert!(!test.state.lock().unwrap().ticking);
        });
    }

    #[tokio::test]
    async fn a_database_with_real_spend_refuses_the_load_test() {
        let store = super::super::store::Memory::default();
        assert!(start(&Js::from_value(&json!({"enabled": true})), &store).await.is_ok());
        super::super::store::Spend::record_spend(&store, "dev", 3.0, &["d".into(), "w".into(), "m".into()]).await.unwrap();
        let refused = start(&Js::from_value(&json!({"enabled": true})), &store).await.err().unwrap();
        assert!(refused.starts_with("load_test_mode is on, but the database at store.postgres_url already holds real spend (a spend row above 0 cents)."), "{refused}");
    }
}
