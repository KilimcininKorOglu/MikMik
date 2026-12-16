use std::collections::{HashMap, HashSet};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use indexmap::{IndexMap, IndexSet};
use serde_json::{json, Map, Value};

use super::super::artifact_autoreact as autoreact;

pub(crate) const MAX_SLUGS: usize = 16;
const ANSWER_MS: u64 = 4_000;
const KEEP: usize = 64;
const RECHECK_MS: u64 = 200;
const RETRY_MS: u64 = 1_000;
pub(crate) const FEATURE: &str = "artifact_yield";

fn log(text: &str) {
    crate::skills::debug_log_line(text);
}

use crate::util::now_ms_i64 as now_ms;

#[derive(Clone, Debug, PartialEq)]
enum Reply {
    Yielded { yielded: Vec<String>, not_held: Vec<String> },
    Refused,
    Timeout,
    Unreachable,
    Gone,
}

#[derive(Clone, Debug)]
struct Answer {
    reply: Reply,
    lost_to: Vec<(String, String)>,
}

type Late = Box<dyn FnOnce(Answer) + Send>;

struct Outstanding {
    asked: HashSet<String>,
    expect_pid: Option<u32>,
    sent_at: i64,
    lost: IndexMap<String, String>,
    resolve: Option<tokio::sync::oneshot::Sender<Answer>>,
    late: Option<Late>,
}

struct Delivered {
    slugs: IndexSet<String>,
    pid: Option<u32>,
    proc_start: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
struct Taken {
    sock: String,
    pid: Option<u32>,
    msg_id: String,
}

struct Claim {
    slugs: HashSet<String>,
    sent_at: i64,
    lost: IndexMap<String, String>,
}

#[derive(Default)]
struct Wire {
    outstanding: IndexMap<String, Outstanding>,
    claims: IndexMap<String, Claim>,
    delivered: IndexMap<String, Delivered>,
    taken_from: HashMap<String, Vec<Taken>>,
}

static WIRE: LazyLock<Mutex<Wire>> = LazyLock::new(Mutex::default);

fn wire<T>(f: impl FnOnce(&mut Wire) -> T) -> T {
    f(&mut WIRE.lock().unwrap_or_else(|poisoned| poisoned.into_inner()))
}

fn trim<V>(map: &mut IndexMap<String, V>) -> Vec<(String, V)> {
    let mut gone = Vec::new();
    while map.len() > KEEP {
        if let Some(entry) = map.shift_remove_index(0) {
            gone.push(entry);
        }
    }
    gone
}

pub(crate) struct Env {
    pub conversation: String,
    pub own: Option<String>,
    pub records: Vec<Value>,
    pub alive: Box<dyn Fn(&Value) -> bool + Send + Sync>,
    pub running: Box<dyn Fn(u32) -> bool + Send + Sync>,
    pub messaging: bool,
    pub cwd: String,
}

impl Env {
    pub(crate) fn session() -> Self {
        let conversation = super::session_runtime().map(|rt| crate::feedback::drafts::session_id(&rt)).unwrap_or_default();
        let running = |pid: u32| i32::try_from(pid).is_ok_and(|pid| pid > 0 && crate::platform::process_exists(pid));
        Env {
            conversation,
            own: crate::peer::active_socket_path(),
            records: super::monitor::registry(),
            alive: Box::new(move |record: &Value| {
                let Some(pid) = record.get("pid").and_then(Value::as_u64).and_then(|pid| u32::try_from(pid).ok()) else { return false };
                let Some(start) = record.get("procStartFt").or_else(|| record.get("procStart")).and_then(Value::as_str) else { return false };
                running(pid) && crate::platform::process_start(pid).is_some_and(|now| now == start)
            }),
            running: Box::new(running),
            messaging: crate::tools::session::cross_session_messaging(),
            cwd: std::env::current_dir().map(|dir| dir.display().to_string()).unwrap_or_default(),
        }
    }
}

fn sock(record: &Value) -> Option<&str> {
    record.get("messagingSocketPath").or_else(|| record.get("sock")).and_then(Value::as_str).filter(|sock| !sock.is_empty())
}

fn pid_of(record: &Value) -> Option<u32> {
    record.get("pid").and_then(Value::as_u64).and_then(|pid| u32::try_from(pid).ok())
}

fn key(socket: &str) -> String {
    crate::peer::key_socket(socket)
}

fn session_at<'a>(env: &'a Env, socket: &str) -> Option<&'a Value> {
    let wanted = key(socket);
    env.records.iter().find(|record| sock(record).is_some_and(|sock| key(sock) == wanted) && (env.alive)(record))
}

fn undelivered(error: &str) -> bool {
    !error.starts_with("Error: ") || error.starts_with("Error: connect ") || error.contains("ENOENT")
}

fn send(target: &str, mut frame: Map<String, Value>, msg_id: Option<String>, pid: Option<u32>) -> Result<(), String> {
    let action = frame.get("action").and_then(Value::as_str).unwrap_or_default().to_string();
    let mut out = Map::new();
    out.insert("type".into(), json!("control"));
    out.append(&mut frame);
    out.insert("msgV".into(), json!(1));
    out.insert("msg_id".into(), json!(msg_id.unwrap_or_else(|| uuid::Uuid::new_v4().to_string())));
    log(&format!("[uds-client] Sending control:{action} to {}", crate::peer::idle::loggable(target)));
    let pid = if cfg!(windows) { None } else { pid };
    crate::peer::idle::send_frame(target, &Value::Object(out), pid)
}

pub(crate) struct Ask<'a> {
    pub holders: &'a [Value],
    pub holders_incomplete: bool,
    pub slugs: Vec<String>,
    pub reason: &'static str,
    pub already_replying: bool,
    pub claim: Option<String>,
}

struct Asked {
    sock: String,
    pid: Option<u32>,
    msg_id: String,
    yielded: Mutex<HashSet<String>>,
}

pub(crate) struct Takeover {
    pub kind: &'static str,
    pub armable: HashSet<String>,
    pub yielded: HashSet<String>,
    pub lost: HashSet<String>,
    asked: Vec<Arc<Asked>>,
    slugs: Vec<String>,
}

impl Takeover {
    fn nothing(kind: &'static str) -> Self {
        Takeover { kind, armable: HashSet::new(), yielded: HashSet::new(), lost: HashSet::new(), asked: Vec::new(), slugs: Vec::new() }
    }

    pub(crate) fn undo(&self, slugs: Option<&HashSet<String>>) {
        for asked in &self.asked {
            hand_back(asked, slugs.cloned(), None, false);
        }
        let ids: HashSet<&str> = self.asked.iter().map(|asked| asked.msg_id.as_str()).collect();
        let named: Vec<String> = match slugs {
            Some(slugs) => slugs.iter().cloned().collect(),
            None => self.slugs.clone(),
        };
        wire(|wire| {
            for slug in named {
                let kept: Vec<Taken> = wire.taken_from.get(&slug).into_iter().flatten().filter(|taken| !ids.contains(taken.msg_id.as_str())).cloned().collect();
                if kept.is_empty() {
                    wire.taken_from.remove(&slug);
                } else {
                    wire.taken_from.insert(slug, kept);
                }
            }
        });
    }
}

fn hand_back(asked: &Asked, only: Option<HashSet<String>>, precautionary: Option<&[String]>, stopped: bool) {
    let slugs: Vec<String> = {
        let mut yielded = asked.yielded.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let slugs: Vec<String> = match precautionary {
            Some(list) => list.to_vec(),
            None => yielded.iter().filter(|slug| only.as_ref().is_none_or(|only| only.contains(*slug))).cloned().collect(),
        };
        for slug in &slugs {
            yielded.remove(slug);
        }
        slugs
    };
    if slugs.is_empty() {
        return;
    }
    let mut frame = Map::new();
    frame.insert("action".into(), json!("unyield_artifact_replies"));
    frame.insert("orig_msg_id".into(), json!(asked.msg_id));
    frame.insert("slugs".into(), json!(slugs));
    if stopped {
        frame.insert("stopped".into(), json!(true));
    }
    release(asked.sock.clone(), frame, asked.pid);
}

fn release(target: String, frame: Map<String, Value>, pid: Option<u32>) {
    std::thread::spawn(move || {
        let Err(error) = send(&target, frame.clone(), None, pid) else { return };
        log(&format!("[reply-yield] release to {} failed: {}", crate::peer::idle::loggable(&target), crate::peer::idle::loggable(&error)));
        let running = pid.is_some_and(|pid| i32::try_from(pid).is_ok_and(|pid| crate::platform::process_exists(pid)));
        if undelivered(&error) && !running {
            return;
        }
        if undelivered(&error) {
            std::thread::sleep(Duration::from_millis(RETRY_MS));
        }
        let _ = send(&target, frame, None, pid);
    });
}

fn returns(slug: &str, asked: &Asked, lost: &HashMap<String, String>, already: bool) -> bool {
    lost.get(slug).is_some_and(|to| *to == crate::peer::idle::own_address(&asked.sock)) || (!already && !autoreact::yielded(slug))
}

fn note_taken(asked: &Asked, already: bool) {
    let yielded: Vec<String> = asked.yielded.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).iter().cloned().collect();
    for slug in yielded {
        wire(|wire| {
            let entries = wire.taken_from.entry(slug.clone()).or_default();
            if !entries.iter().any(|taken| taken.msg_id == asked.msg_id) {
                entries.push(Taken { sock: asked.sock.clone(), pid: asked.pid, msg_id: asked.msg_id.clone() });
            }
        });
        if already && (!autoreact::enabled() || super::is_stopped(&slug) || autoreact::stopped_here(&slug) && !autoreact::paused(&slug)) {
            taken_slug_stopped(&slug);
        }
    }
}

fn claim(slugs: &[String], at: i64) -> String {
    let mut random = uuid::Uuid::new_v4().as_u128() as u64;
    let mut tail = String::new();
    while random > 0 && tail.len() < 11 {
        tail.push(std::char::from_digit((random % 36) as u32, 36).unwrap_or('0'));
        random /= 36;
    }
    let id = format!("claim-{at}-{tail}");
    wire(|wire| wire.claims.insert(id.clone(), Claim { slugs: slugs.iter().cloned().collect(), sent_at: at, lost: IndexMap::new() }));
    id
}

pub(crate) fn forget_delivered(slug: &str) {
    wire(|wire| wire.delivered.retain(|_, delivered| !(delivered.slugs.shift_remove(slug) && delivered.slugs.is_empty())));
}

pub(crate) async fn request(env: &Env, ask: Ask<'_>) -> Takeover {
    let id = ask.claim.clone();
    let mut takeover = take_over(env, ask).await;
    if let Some(claim) = id.and_then(|id| wire(|wire| wire.claims.shift_remove(&id))) {
        takeover.lost = claim.lost.into_keys().collect();
    }
    takeover
}

pub(crate) async fn claim_replies(slug: String, url: String, name: String, conversation: String) {
    let id = claim(std::slice::from_ref(&slug), now_ms());
    let lookup = conversation.clone();
    let (holders, unproven) = tokio::task::spawn_blocking(move || super::monitor::registry_holders(&lookup)).await.unwrap_or_default();
    let mut env = Env::session();
    env.conversation = conversation;
    if let Some(notice) = claim_with(&env, &holders, unproven, &slug, &url, &name, id).await {
        super::passive_notice(notice);
    }
}

async fn claim_with(env: &Env, holders: &[Value], unproven: bool, slug: &str, url: &str, name: &str, id: String) -> Option<String> {
    if holders.is_empty() {
        wire(|wire| wire.claims.shift_remove(&id));
        return None;
    }
    let ask = Ask { holders, holders_incomplete: unproven, slugs: vec![slug.to_string()], reason: "claim", already_replying: true, claim: Some(id) };
    let takeover = request(env, ask).await;
    let took = takeover.yielded.contains(slug);
    let lost = !took && takeover.lost.contains(slug);
    let (summary, event) = if took {
        (
            format!("Another session of this conversation handed its replies on {name} to this one"),
            format!("Another live session of this same conversation was also armed to reply to comments on {url}; it paused its replies at this session's request, so only this session answers them now. Nothing to do; do not stop a watch on your own."),
        )
    } else if lost {
        (
            format!("This session handed its replies on {name} to another session of this conversation"),
            format!("Another live session of this same conversation claimed the replies to comments on {url} a moment after this one; this session paused its own at that session's request, so only that session answers them now. Nothing to do \u{2014} a publish the user asks for here takes them back; do not republish or stop a watch on your own."),
        )
    } else {
        (
            format!("Another session of this conversation is open while replies are armed on {name}"),
            format!("Another live session of this same conversation is running. If it is also replying to comments on {url}, every comment will get a reply from both sessions until one stops. Tell the user; they can end either session's live-updates task in /tasks. Do not stop a watch on your own."),
        )
    };
    Some(super::lifecycle_notice(&summary, &event))
}

async fn take_over(env: &Env, ask: Ask<'_>) -> Takeover {
    if !env.messaging {
        return Takeover::nothing("messaging_off");
    }
    let Some(own) = env.own.clone().filter(|_| !ask.holders.is_empty()) else { return Takeover::nothing("no_inbox") };
    let from = crate::peer::idle::own_address(&own);
    let own_record = |records: &[Value]| records.iter().find(|record| pid_of(record) == Some(std::process::id())).cloned();
    let mut record = own_record(&env.records);
    if record.as_ref().and_then(|record| record.get("sessionId")).and_then(Value::as_str) != Some(env.conversation.as_str()) {
        tokio::time::sleep(Duration::from_millis(RECHECK_MS)).await;
        record = own_record(&super::monitor::registry());
    }
    let Some(record) = record.filter(|record| record.get("sessionId").and_then(Value::as_str) == Some(env.conversation.as_str())) else {
        return Takeover::nothing("registry_stale");
    };
    let tmux = record.get("tmux").and_then(Value::as_str).map(str::to_string);
    if ask.holders_incomplete && !ask.already_replying {
        return Takeover::nothing("holder_unreachable");
    }
    let claim_lost: HashMap<String, String> = ask
        .claim
        .as_ref()
        .and_then(|id| wire(|wire| wire.claims.get(id).map(|claim| claim.lost.clone().into_iter().collect())))
        .unwrap_or_default();
    let slugs: Vec<String> = ask.slugs.iter().filter(|slug| !claim_lost.contains_key(*slug)).take(MAX_SLUGS).cloned().collect();
    if slugs.is_empty() {
        return Takeover::nothing("nothing_freed");
    }
    let own_key = key(&own);
    let mut targets = Vec::new();
    for holder in ask.holders {
        let features = holder.get("peerFeatures").and_then(Value::as_array);
        let capable = features.is_some_and(|features| features.iter().any(|feature| feature.as_str() == Some(FEATURE)));
        let background = holder.get("kind").is_some_and(|kind| kind.as_str() != Some("interactive"));
        match sock(holder) {
            Some(sock) if capable && key(sock) != own_key && !background => targets.push((sock.to_string(), pid_of(holder))),
            _ if ask.already_replying => continue,
            _ => return Takeover::nothing("holder_unreachable"),
        }
    }
    if targets.is_empty() {
        return Takeover::nothing("holder_unreachable");
    }
    let claimed_at = ask.claim.as_ref().and_then(|id| wire(|wire| wire.claims.get(id).map(|claim| claim.sent_at))).unwrap_or_else(now_ms);
    let already = ask.already_replying;
    let asked: Vec<Arc<Asked>> =
        targets.iter().map(|(sock, pid)| Arc::new(Asked { sock: sock.clone(), pid: *pid, msg_id: uuid::Uuid::new_v4().to_string(), yielded: Mutex::new(HashSet::new()) })).collect();
    let taken_now: Arc<Mutex<HashSet<String>>> = Arc::default();
    let mut waits = Vec::new();
    for one in &asked {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let late_asked = one.clone();
        let late_taken = taken_now.clone();
        let late_claim = ask.claim.clone();
        let late: Late = Box::new(move |answer: Answer| {
            let Reply::Yielded { yielded, .. } = answer.reply else { return };
            late_asked.yielded.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).extend(yielded);
            let mut lost: HashMap<String, String> =
                late_claim.as_ref().and_then(|id| wire(|wire| wire.claims.get(id).map(|claim| claim.lost.clone().into_iter().collect()))).unwrap_or_default();
            lost.extend(answer.lost_to);
            let taken = late_taken.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).clone();
            let back: HashSet<String> = late_asked
                .yielded
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .iter()
                .filter(|slug| if lost.contains_key(*slug) { returns(slug, &late_asked, &lost, already) } else { !already && !taken.contains(*slug) })
                .cloned()
                .collect();
            hand_back(&late_asked, Some(back), None, false);
            note_taken(&late_asked, already);
        });
        wire(|wire| {
            wire.outstanding.insert(
                one.msg_id.clone(),
                Outstanding { asked: slugs.iter().cloned().collect(), expect_pid: one.pid, sent_at: claimed_at, lost: IndexMap::new(), resolve: Some(tx), late: Some(late) },
            );
            for (_, mut gone) in trim(&mut wire.outstanding) {
                if let Some(resolve) = gone.resolve.take() {
                    let _ = resolve.send(Answer { reply: Reply::Timeout, lost_to: gone.lost.into_iter().collect() });
                }
            }
        });
        let mut requester = Map::new();
        requester.insert("cwd".into(), json!(env.cwd));
        if let Some(tmux) = &tmux {
            requester.insert("tmux".into(), json!(tmux));
        }
        let mut frame = Map::new();
        frame.insert("action".into(), json!("yield_artifact_replies"));
        frame.insert("from".into(), json!(from));
        frame.insert("session_id".into(), json!(env.conversation));
        frame.insert("slugs".into(), json!(slugs));
        frame.insert("reason".into(), json!(ask.reason));
        frame.insert("sent_at".into(), json!(now_ms()));
        frame.insert("claimed_at".into(), json!(claimed_at));
        frame.insert("requester".into(), Value::Object(requester));
        let one = one.clone();
        let running = |pid: Option<u32>| pid.is_some_and(|pid| (env.running)(pid));
        let sent = {
            let (target, msg_id, pid) = (one.sock.clone(), one.msg_id.clone(), one.pid);
            tokio::task::spawn_blocking(move || send(&target, frame, Some(msg_id), pid)).await.unwrap_or_else(|error| Err(error.to_string()))
        };
        let early = match sent {
            Err(error) if undelivered(&error) => {
                let lost_to: Vec<(String, String)> = wire(|wire| wire.outstanding.shift_remove(&one.msg_id).map(|gone| gone.lost.into_iter().collect()).unwrap_or_default());
                Some(Answer { reply: if running(one.pid) { Reply::Unreachable } else { Reply::Gone }, lost_to })
            }
            _ => None,
        };
        let msg_id = one.msg_id.clone();
        waits.push(async move {
            if let Some(answer) = early {
                return answer;
            }
            match tokio::time::timeout(Duration::from_millis(ANSWER_MS), rx).await {
                Ok(Ok(answer)) => answer,
                _ => wire(|wire| {
                    let lost_to = wire.outstanding.get_mut(&msg_id).map(|outstanding| {
                        outstanding.resolve = None;
                        outstanding.lost.clone().into_iter().collect()
                    });
                    Answer { reply: Reply::Timeout, lost_to: lost_to.unwrap_or_default() }
                }),
            }
        });
    }
    let answers = futures_util::future::join_all(waits).await;
    let mut lost: HashMap<String, String> = claim_lost;
    let (mut yielded_by, mut not_held_by, mut answered_by) = (HashMap::<String, usize>::new(), HashMap::<String, usize>::new(), HashMap::<String, usize>::new());
    let (mut complete, mut refused, mut heard) = (true, false, 0usize);
    for (answer, one) in answers.iter().zip(&asked) {
        lost.extend(answer.lost_to.iter().cloned());
        match &answer.reply {
            Reply::Gone => continue,
            Reply::Unreachable => {
                heard += 1;
                complete = false;
            }
            Reply::Yielded { yielded, not_held } => {
                heard += 1;
                one.yielded.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).extend(yielded.iter().cloned());
                for slug in yielded {
                    *yielded_by.entry(slug.clone()).or_default() += 1;
                }
                for slug in not_held {
                    *not_held_by.entry(slug.clone()).or_default() += 1;
                }
                for slug in yielded.iter().chain(not_held).collect::<HashSet<_>>() {
                    *answered_by.entry(slug.clone()).or_default() += 1;
                }
            }
            Reply::Refused => {
                heard += 1;
                complete = false;
                refused = true;
            }
            Reply::Timeout => {
                heard += 1;
                complete = false;
            }
        }
    }
    let mut armable = HashSet::new();
    let mut now_yielded = HashSet::new();
    if complete && !refused {
        for slug in &slugs {
            if lost.contains_key(slug) || answered_by.get(slug).copied().unwrap_or(0) != heard {
                continue;
            }
            if yielded_by.get(slug).copied().unwrap_or(0) > 0 {
                armable.insert(slug.clone());
                now_yielded.insert(slug.clone());
            } else if not_held_by.get(slug).copied().unwrap_or(0) == heard {
                armable.insert(slug.clone());
            }
        }
    }
    taken_now.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).extend(armable.iter().cloned());
    if already {
        for one in &asked {
            for slug in one.yielded.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).iter() {
                if !lost.contains_key(slug) {
                    now_yielded.insert(slug.clone());
                }
            }
        }
    }
    for one in &asked {
        let back: HashSet<String> = one
            .yielded
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .iter()
            .filter(|slug| if lost.contains_key(*slug) { returns(slug, one, &lost, already) } else { !already && !armable.contains(*slug) })
            .cloned()
            .collect();
        if !back.is_empty() {
            hand_back(one, Some(back), None, false);
        }
    }
    if !already {
        for (answer, one) in answers.iter().zip(&asked) {
            if answer.reply == Reply::Timeout {
                hand_back(one, None, Some(&slugs), false);
            }
        }
    }
    for one in &asked {
        note_taken(one, already);
    }
    let kind = if armable.is_empty() { "nothing_freed" } else { "took_over" };
    Takeover { kind, armable, yielded: now_yielded, lost: HashSet::new(), asked, slugs }
}

fn answered(value: &Value, pid: Option<u32>) {
    let text = |key: &str| value.get(key).and_then(Value::as_str);
    let list_ok = |key: &str| value.get(key).is_none_or(|list| list.is_array());
    let Some(orig) = text("orig_msg_id").filter(|id| id.encode_utf16().count() <= 128) else {
        log("[uds-messaging] artifact_replies_yielded dropped: malformed frame");
        return;
    };
    if !list_ok("yielded") || !list_ok("not_held") || value.get("refused").is_some_and(|refused| !refused.is_boolean()) {
        log("[uds-messaging] artifact_replies_yielded dropped: malformed frame");
        return;
    }
    let settled = wire(|wire| {
        let Some(outstanding) = wire.outstanding.get(orig) else { return None };
        if outstanding.expect_pid.is_some() && pid.is_some() && outstanding.expect_pid != pid {
            return Some(None);
        }
        let mut outstanding = wire.outstanding.shift_remove(orig).expect("present");
        let asked = |key: &str| -> Vec<String> {
            value.get(key).and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).filter(|slug| outstanding.asked.contains(*slug)).map(str::to_string).collect()
        };
        let reply = if value.get("refused") == Some(&Value::Bool(true)) { Reply::Refused } else { Reply::Yielded { yielded: asked("yielded"), not_held: asked("not_held") } };
        let answer = Answer { reply, lost_to: std::mem::take(&mut outstanding.lost).into_iter().collect() };
        Some(Some(match outstanding.resolve.take() {
            Some(resolve) => {
                let _ = resolve.send(answer);
                None
            }
            None => outstanding.late.take().map(|late| (late, answer)),
        }))
    });
    match settled {
        None => log("[uds-messaging] artifact_replies_yielded dropped: uncorrelated or already settled"),
        Some(None) | Some(Some(None)) => {}
        Some(Some(Some((late, answer)))) => late(answer),
    }
}

fn release_taken(slug: &str, stopped: bool) {
    if autoreact::yielded(slug) {
        return;
    }
    let Some(taken) = wire(|wire| wire.taken_from.remove(slug)) else { return };
    for one in taken {
        let mut frame = Map::new();
        frame.insert("action".into(), json!("unyield_artifact_replies"));
        frame.insert("orig_msg_id".into(), json!(one.msg_id));
        frame.insert("slugs".into(), json!([slug]));
        if stopped {
            frame.insert("stopped".into(), json!(true));
        }
        release(one.sock, frame, one.pid);
    }
}

pub(crate) fn taken_slug_stopped(slug: &str) {
    release_taken(slug, true);
}

pub(crate) fn hand_back_taken(slug: &str) {
    release_taken(slug, false);
}

fn contest(wire: &mut Wire, frame: &Value, slugs: &[String], from: &str, own: &str) -> bool {
    let at = frame.get("claimed_at").and_then(Value::as_f64).or_else(|| frame.get("sent_at").and_then(Value::as_f64)).unwrap_or(0.0) as i64;
    let own_address = crate::peer::idle::own_address(own);
    let mut refuse = false;
    let mut contest_one = |asked: &HashSet<String>, sent_at: i64, lost: &mut IndexMap<String, String>| {
        if !slugs.iter().any(|slug| asked.contains(slug)) {
            return;
        }
        if at > sent_at || at == sent_at && from > own_address.as_str() {
            for slug in slugs.iter().filter(|slug| asked.contains(*slug)) {
                lost.insert(slug.clone(), from.to_string());
            }
        } else {
            refuse = true;
        }
    };
    for (_, claim) in wire.claims.iter_mut() {
        contest_one(&claim.slugs, claim.sent_at, &mut claim.lost);
    }
    for (_, outstanding) in wire.outstanding.iter_mut().filter(|(_, outstanding)| outstanding.resolve.is_some()) {
        contest_one(&outstanding.asked, outstanding.sent_at, &mut outstanding.lost);
    }
    refuse
}

fn revert(msg_id: &str, slugs: &[String], stopped: &HashSet<String>, transferring: &HashSet<String>) -> Vec<String> {
    let back = wire(|wire| {
        let delivered = wire.delivered.get_mut(msg_id)?;
        let back: Vec<String> = slugs.iter().filter(|slug| delivered.slugs.shift_remove(*slug)).cloned().collect();
        if delivered.slugs.is_empty() {
            wire.delivered.shift_remove(msg_id);
        }
        Some(back)
    });
    match back {
        Some(back) if !back.is_empty() => holder_reverted(msg_id, &back, stopped, transferring),
        _ => Vec::new(),
    }
}

fn reap(env: &Env, transferring: &HashSet<String>) -> Vec<String> {
    let gone: Vec<(String, Vec<String>)> = wire(|wire| {
        wire.delivered.iter().filter(|(_, delivered)| delivered.pid.is_some_and(|pid| !(env.running)(pid))).map(|(id, delivered)| (id.clone(), delivered.slugs.iter().cloned().collect())).collect()
    });
    let reused: Vec<(String, Vec<String>)> = wire(|wire| {
        wire.delivered
            .iter()
            .filter(|(_, delivered)| {
                delivered.pid.is_some_and(|pid| (env.running)(pid))
                    && delivered.proc_start.as_ref().is_some_and(|start| delivered.pid.and_then(crate::platform::process_start).is_some_and(|now| now != *start))
            })
            .map(|(id, delivered)| (id.clone(), delivered.slugs.iter().cloned().collect()))
            .collect()
    });
    let mut back = Vec::new();
    for (id, slugs) in gone.into_iter().chain(reused) {
        back.extend(revert(&id, &slugs, &HashSet::new(), transferring));
    }
    back
}

fn holder_reverted(msg_id: &str, slugs: &[String], stopped: &HashSet<String>, transferring: &HashSet<String>) -> Vec<String> {
    let outcome = autoreact::yield_back(msg_id, slugs, stopped);
    for slug in &outcome.stopped_here {
        super::monitor::stopped(slug);
        taken_slug_stopped(slug);
    }
    for slug in &outcome.released {
        hand_back_taken(slug);
    }
    let shown: Vec<String> = outcome.back.iter().filter(|slug| outcome.announced.contains(*slug) && !autoreact::stopped_here(slug) && autoreact::is_wired(slug) && !transferring.contains(*slug)).cloned().collect();
    if !shown.is_empty() {
        holder_notice(Notice::Reverted, &shown, None);
    }
    let elsewhere: Vec<String> = outcome.back.iter().filter(|slug| outcome.announced.contains(*slug) && outcome.stopped_elsewhere.contains(*slug)).cloned().collect();
    if !elsewhere.is_empty() {
        holder_notice(Notice::StoppedElsewhere, &elsewhere, None);
    }
    outcome.back
}

enum Notice {
    Yielded,
    Reverted,
    StoppedElsewhere,
}

fn named(urls: &[String]) -> String {
    let shown = &urls[..urls.len().min(2)];
    let more = urls.len() - shown.len();
    format!("{}{}", shown.join(", "), if more > 0 { format!(" and {more} more") } else { String::new() })
}

pub(crate) fn yielded_line(urls: &[String], reason: &str, requester: &Value, now: i64) -> String {
    let mut record = json!({"kind": "interactive"});
    for field in ["cwd", "tmux"] {
        if let Some(text) = requester.get(field).and_then(Value::as_str) {
            record[field] = json!(text);
        }
    }
    let place = super::monitor::place(&record, now);
    let to = if reason == "resume" {
        format!("the session that just resumed this conversation in {place}")
    } else {
        format!("another session of this conversation ({place}), which just published or resumed them there")
    };
    format!(
        "Automatic replies to comments on {} moved to {to}; this session keeps watching for new versions only. To take them back here, publish the Artifact again or ask Claude to resume its replies.",
        named(urls)
    )
}

pub(crate) fn reverted_line(urls: &[String]) -> String {
    format!("Automatic replies to comments on {} are back in this session: the other session of this conversation did not keep them (it could not take them over, or it has since exited).", named(urls))
}

pub(crate) fn stopped_elsewhere_line(urls: &[String]) -> String {
    format!(
        "Automatic replies to comments on {} were stopped in the other session of this conversation, so they stay off here too. To turn them back on, publish the Artifact again or ask Claude to resume its replies.",
        named(urls)
    )
}

fn model_notice(kind: &Notice, count: usize) -> String {
    let (summary, event) = match kind {
        Notice::Yielded => (
            format!("Comment replies on {count} Artifact(s) moved to another session of this conversation"),
            "Automatic replies to comments on the Artifact(s) this session was answering moved to another session of this same conversation on this machine, at its request; this session keeps its version watch only. Nothing to do \u{2014} do not stop or re-arm a watch on your own; a publish the user asks for here takes them back.",
        ),
        Notice::Reverted => (
            format!("Comment replies on {count} Artifact(s) are back with this session"),
            "The automatic comment replies are back with this session: the other session of this conversation did not keep them (it could not take them over, or it has since exited).",
        ),
        Notice::StoppedElsewhere => (
            format!("Comment replies on {count} Artifact(s) were stopped in the other session"),
            "The automatic comment replies this session had handed to another session of this conversation were stopped by the user there; they stay stopped here too. Nothing to do unless the user asks to resume them or to publish again.",
        ),
    };
    super::lifecycle_notice(&summary, event)
}

fn holder_notice(kind: Notice, slugs: &[String], yielded: Option<(&str, &Value)>) {
    let interactive = super::session_runtime().is_some_and(|rt| rt.interactive);
    if !interactive {
        let what = match kind {
            Notice::Yielded => "yielded Artifact comment replies for {n} Artifact(s) to another session of this conversation",
            Notice::Reverted => "{n} yielded Artifact reply hand-off(s) came back to this session",
            Notice::StoppedElsewhere => "{n} yielded Artifact reply hand-off(s) came back stopped by the other session",
        };
        log(&format!("[headless] {}", what.replace("{n}", &slugs.len().to_string())));
        super::passive_notice(model_notice(&kind, slugs.len()));
        return;
    }
    let urls: Vec<String> = slugs.iter().map(|slug| crate::tools::artifact::artifact_url(slug)).collect();
    let text = match (kind, yielded) {
        (Notice::Yielded, Some((reason, requester))) => yielded_line(&urls, reason, requester, now_ms()),
        (Notice::Yielded, None) => return,
        (Notice::Reverted, _) => reverted_line(&urls),
        (Notice::StoppedElsewhere, _) => stopped_elsewhere_line(&urls),
    };
    super::monitor::notify_row(text);
}

fn hand_over(env: &Env, frame: &Value, reply_to: &str, pid: Option<u32>, proc_start: Option<String>, refuse: bool) {
    let Some(own) = env.own.as_deref() else { return };
    let slugs: Vec<String> = frame["slugs"].as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_string).collect();
    let msg_id = frame["msg_id"].as_str().unwrap_or_default().to_string();
    let from = frame["from"].as_str().unwrap_or_default();
    let now = now_ms();
    let sent_at = frame["sent_at"].as_f64().unwrap_or(0.0) as i64;
    let stale = now - sent_at > ANSWER_MS as i64 - 500 || sent_at > now + 1_000 || frame.get("claimed_at").and_then(Value::as_f64).is_some_and(|at| at as i64 > sent_at + 1_000);
    let mut handed: Option<(Vec<String>, Vec<String>)> = None;
    let answer = if refuse {
        None
    } else if stale {
        log("[reply-yield] yield_request_stale");
        None
    } else if wire(|wire| contest(wire, frame, &slugs, from, own)) {
        None
    } else {
        let transferring: HashSet<String> = slugs.iter().cloned().collect();
        reap(env, &transferring);
        let full = wire(|wire| wire.delivered.len() >= KEEP && (pid.is_none() || !wire.delivered.values().any(|delivered| delivered.pid == pid)));
        if full {
            log("[reply-yield] yield_table_full");
            None
        } else {
            let (yielded, not_held, newly) = autoreact::hand_over(&slugs, &msg_id);
            handed = Some((yielded.clone(), newly));
            Some((yielded, not_held))
        }
    };
    let mut body = Map::new();
    body.insert("action".into(), json!("artifact_replies_yielded"));
    body.insert("orig_msg_id".into(), json!(msg_id));
    match &answer {
        None => {
            body.insert("yielded".into(), json!([]));
            body.insert("not_held".into(), json!([]));
            body.insert("refused".into(), json!(true));
        }
        Some((yielded, not_held)) => {
            body.insert("yielded".into(), json!(yielded.iter().take(MAX_SLUGS).collect::<Vec<_>>()));
            body.insert("not_held".into(), json!(not_held.iter().take(MAX_SLUGS).collect::<Vec<_>>()));
        }
    }
    body.insert("from".into(), json!(crate::peer::idle::own_address(own)));
    let handed = handed.filter(|(yielded, _)| !yielded.is_empty());
    if let Some((yielded, _)) = &handed {
        let reverted = wire(|wire| {
            let earlier = wire.delivered.shift_remove(&msg_id);
            let mut slugs: IndexSet<String> = earlier.as_ref().map(|earlier| earlier.slugs.clone()).unwrap_or_default();
            slugs.extend(yielded.iter().cloned());
            let pid = pid.or_else(|| earlier.as_ref().and_then(|earlier| earlier.pid));
            let proc_start = proc_start.clone().or_else(|| earlier.and_then(|earlier| earlier.proc_start));
            wire.delivered.insert(msg_id.clone(), Delivered { slugs, pid, proc_start });
            let mut gone = Vec::new();
            while wire.delivered.len() > KEEP {
                let Some(at) = wire.delivered.iter().position(|(id, delivered)| *id != msg_id && pid.is_some() && delivered.pid == pid) else { break };
                if let Some(entry) = wire.delivered.shift_remove_index(at) {
                    gone.push(entry);
                }
            }
            gone.extend(trim(&mut wire.delivered));
            gone
        });
        for (id, delivered) in reverted {
            holder_reverted(&id, &delivered.slugs.into_iter().collect::<Vec<_>>(), &HashSet::new(), &HashSet::new());
        }
    }
    let reason = frame["reason"].as_str().unwrap_or("claim").to_string();
    let requester = frame.get("requester").cloned().unwrap_or(Value::Null);
    let target = reply_to.to_string();
    let delivered_cb = move |newly: &[String]| {
        let shown: Vec<String> = newly.iter().filter(|slug| autoreact::yielded(slug)).cloned().collect();
        autoreact::announce(&shown);
        if !shown.is_empty() {
            holder_notice(Notice::Yielded, &shown, Some((reason.as_str(), &requester)));
        }
    };
    let id = msg_id.clone();
    std::thread::spawn(move || {
        let sent = send(&target, body.clone(), None, pid);
        let Some((yielded, newly)) = handed else { return };
        match sent {
            Ok(()) => delivered_cb(&newly),
            Err(error) => {
                log(&format!("[reply-yield] answer to {} failed: {}", crate::peer::idle::loggable(&target), crate::peer::idle::loggable(&error)));
                if undelivered(&error) {
                    log("[reply-yield] yield_answer_undelivered");
                    revert(&id, &yielded, &HashSet::new(), &HashSet::new());
                } else {
                    let _ = send(&target, body, None, pid);
                    delivered_cb(&newly);
                }
            }
        }
    });
}

fn handed_back(env: &Env, value: &Value, pid: Option<u32>) {
    let malformed = value.get("orig_msg_id").and_then(Value::as_str).is_none_or(|id| id.encode_utf16().count() > 128)
        || value.get("slugs").and_then(Value::as_array).is_none_or(|slugs| slugs.len() > MAX_SLUGS || slugs.iter().any(|slug| !slug.is_string()))
        || value.get("stopped").is_some_and(|stopped| !stopped.is_boolean());
    let orig = value.get("orig_msg_id").and_then(Value::as_str).unwrap_or_default();
    let known = !malformed && wire(|wire| wire.delivered.get(orig).is_some_and(|delivered| delivered.pid.is_none() || pid.is_none() || delivered.pid == pid));
    if !known {
        log("[uds-messaging] unyield_artifact_replies dropped: malformed, uncorrelated or already handed back");
        return;
    }
    let slugs: Vec<String> = value["slugs"].as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_string).collect();
    let stopped: HashSet<String> = if value.get("stopped") == Some(&Value::Bool(true)) { slugs.iter().cloned().collect() } else { HashSet::new() };
    revert(orig, &slugs, &stopped, &HashSet::new());
    reap(env, &HashSet::new());
}

fn requested(env: &Env, value: &Value, pid: Option<u32>) {
    let text = |key: &str, max: usize| value.get(key).and_then(Value::as_str).filter(|text| text.encode_utf16().count() <= max);
    let finite = |key: &str| value.get(key).and_then(Value::as_f64).is_some_and(f64::is_finite);
    let requester_ok = value.get("requester").is_none_or(|requester| {
        requester.as_object().is_some_and(|requester| ["cwd", "tmux"].iter().all(|field| requester.get(*field).is_none_or(Value::is_string)))
    });
    let slugs_ok = value.get("slugs").and_then(Value::as_array).is_some_and(|slugs| slugs.len() <= MAX_SLUGS && slugs.iter().all(|slug| slug.as_str().is_some_and(|slug| slug.encode_utf16().count() <= 128)));
    let well_formed = text("from", 512).is_some()
        && text("msg_id", 128).is_some_and(|id| !id.is_empty())
        && text("session_id", 512).is_some()
        && slugs_ok
        && finite("sent_at")
        && value.get("claimed_at").is_none_or(|_| finite("claimed_at"))
        && requester_ok;
    if !well_formed {
        log("[uds-messaging] yield_artifact_replies dropped: malformed frame");
        return;
    }
    let mut frame = value.clone();
    if !matches!(frame["reason"].as_str(), Some("resume" | "claim")) {
        frame["reason"] = json!("claim");
    }
    let from = text("from", 512).unwrap_or_default();
    let reply_to = env.own.as_deref().and_then(|own| crate::peer::idle::vetted_reply_target(from, pid, own));
    let (Some(own), Some(reply_to)) = (env.own.as_deref(), reply_to) else {
        log(&format!(
            "[uds-messaging] yield_artifact_replies dropped: {} ({})",
            if env.own.is_none() { "own inbox not bound" } else { "reply address unshaped or outside our socket namespace" },
            crate::peer::idle::loggable(from)
        ));
        return;
    };
    if key(&reply_to) == key(own) {
        log("[uds-messaging] yield_artifact_replies dropped: reply target is this session");
        return;
    }
    let requester = session_at(env, &reply_to);
    let verified = requester.filter(|record| {
        record.get("sessionId").and_then(Value::as_str) == Some(env.conversation.as_str()) && (pid.is_none() || pid_of(record) == pid)
    });
    let Some(requester) = verified else {
        log(&format!("[uds-messaging] yield_artifact_replies refused: requester is not a verified live session of this conversation ({})", crate::peer::idle::loggable(from)));
        hand_over(env, &frame, &reply_to, pid, None, true);
        return;
    };
    let record_pid = pid_of(requester);
    let proc_start = (pid.is_none() || pid == record_pid).then(|| requester.get("procStartFt").or_else(|| requester.get("procStart")).and_then(Value::as_str).map(str::to_string)).flatten();
    hand_over(env, &frame, &reply_to, pid.or(record_pid), proc_start, false);
}

pub(crate) fn control(env: &Env, value: &Value, pid: Option<u32>) -> bool {
    match value.get("action").and_then(Value::as_str) {
        Some("yield_artifact_replies") => requested(env, value, pid),
        Some("unyield_artifact_replies") => handed_back(env, value, pid),
        Some("artifact_replies_yielded") => answered(value, pid),
        _ => return false,
    }
    true
}

#[cfg(all(test, unix))]
#[path = "artifact_yield_tests.rs"]
mod tests;
