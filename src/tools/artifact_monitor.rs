use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};

use indexmap::{IndexMap, IndexSet};

use serde_json::{json, Map, Value};

use super::super::Runtime;

pub(crate) const RECORD: &str = "artifact-comment-monitor";
const KEEP: usize = 64;
const TITLE_MAX: usize = 256;
const AGE_CAP_MS: i64 = 7_776_000_000;
const HOLDER_FIELDS: [&str; 5] = ["holderPid", "holderProcStart", "holderProcStartFt", "holderJob", "holderPidSpace"];

fn now_ms() -> f64 {
    chrono::Utc::now().timestamp_millis() as f64
}

fn state_of(entry: &Value) -> Option<&str> {
    entry.get("state").and_then(Value::as_str)
}

fn is_armed(entry: &Value) -> bool {
    state_of(entry) == Some("armed")
}

fn is_stopped(entry: &Value) -> bool {
    state_of(entry) == Some("stopped")
}

fn written(entry: &Value) -> f64 {
    entry.get("writtenAtMs").and_then(Value::as_f64).unwrap_or(0.0)
}

fn written_or_least(entry: &Value) -> f64 {
    entry.get("writtenAtMs").and_then(Value::as_f64).filter(|ms| ms.is_finite()).unwrap_or(f64::NEG_INFINITY)
}

fn written_or_most(entry: &Value) -> f64 {
    entry.get("writtenAtMs").and_then(Value::as_f64).filter(|ms| ms.is_finite()).unwrap_or(f64::INFINITY)
}

fn utf16_len(text: &str) -> usize {
    text.encode_utf16().count()
}

fn with_title(mut entry: Map<String, Value>, title: Option<&Value>) -> Value {
    if let Some(title) = title {
        entry.insert("title".into(), title.clone());
    }
    Value::Object(entry)
}

fn stopped_entry(at: f64, title: Option<&Value>) -> Value {
    let mut entry = Map::new();
    entry.insert("state".into(), json!("stopped"));
    entry.insert("writtenAtMs".into(), json!(at));
    with_title(entry, title)
}

#[derive(Clone, PartialEq, Debug, Default)]
enum Written {
    #[default]
    Nothing,
    Owed,
    Print(String),
}

const PARKED_MAX: usize = 32;
const FORGOTTEN_MAX: usize = 1024;

#[derive(Clone, Debug, Default)]
struct Parked {
    path: Option<PathBuf>,
    line: Map<String, Value>,
    traveling: Option<HashSet<String>>,
}

#[derive(Clone, Debug, PartialEq)]
pub(super) struct Line {
    pub sid: String,
    pub path: PathBuf,
    pub line: Map<String, Value>,
}

#[derive(Default)]
pub(super) struct Store {
    sid: Option<String>,
    by_slug: Map<String, Value>,
    pending_restore: Option<Map<String, Value>>,
    last_written: Written,
    torn_stops: IndexSet<String>,
    path: Option<PathBuf>,
    on_file: bool,
    wrote_current: bool,
    left_with: Option<(String, HashSet<String>)>,
    parked: IndexMap<String, Parked>,
    pending: IndexMap<String, Line>,
    owed: IndexMap<String, Line>,
    forgotten_at: IndexMap<String, f64>,
    exit_stamped: bool,
}

pub(super) struct Hooks<'a> {
    pub wired: &'a dyn Fn(&str) -> bool,
    pub latched: &'a dyn Fn(&str) -> bool,
    pub latch: &'a dyn Fn(&str),
    pub write: &'a mut dyn FnMut(Value) -> bool,
}

static STORE: LazyLock<Mutex<Store>> = LazyLock::new(Mutex::default);

fn lock_store() -> std::sync::MutexGuard<'static, Store> {
    STORE.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn entries(by_slug: &Map<String, Value>) -> Map<String, Value> {
    let mut rows: Vec<(&String, &Value)> = by_slug.iter().collect();
    rows.sort_by(|(_, a), (_, b)| is_stopped(b).cmp(&is_stopped(a)).then_with(|| written(b).partial_cmp(&written(a)).unwrap_or(std::cmp::Ordering::Equal)));
    rows.into_iter().take(KEEP).map(|(slug, entry)| (slug.clone(), entry.clone())).collect()
}

fn fingerprint(artifacts: &Map<String, Value>) -> String {
    let field = |entry: &Value, key: &str| entry.get(key).cloned().unwrap_or(Value::Null);
    let mut rows: Vec<Value> = artifacts
        .iter()
        .map(|(slug, entry)| {
            let start = entry.get("holderProcStart").or_else(|| entry.get("holderProcStartFt")).cloned().unwrap_or(Value::Null);
            json!([slug, field(entry, "state"), field(entry, "writtenAtMs"), field(entry, "title"), field(entry, "holder"), field(entry, "holderPid"), start, field(entry, "holderJob"), field(entry, "holderPidSpace")])
        })
        .collect();
    rows.sort_by_key(|row| row.to_string());
    Value::Array(rows).to_string()
}

fn record_of(sid: &str, artifacts: Map<String, Value>) -> Value {
    json!({"type": RECORD, "v": 1, "sessionId": sid, "artifacts": artifacts})
}

fn changed(store: &Store, artifacts: &Map<String, Value>) -> bool {
    store.last_written != Written::Print(fingerprint(artifacts)) && !(store.last_written == Written::Nothing && artifacts.is_empty())
}

fn queue_line(store: &mut Store, hooks: &mut Hooks<'_>, sid: &str, path: Option<&Path>, line: Map<String, Value>) {
    let Some(path) = path else { return };
    store.owed.shift_remove(sid);
    if store.sid.as_deref() == Some(sid) {
        store.last_written = Written::Owed;
        save(store, hooks);
        return;
    }
    store.pending.insert(sid.to_string(), Line { sid: sid.to_string(), path: path.to_path_buf(), line });
}

fn settle_traveling(store: &mut Store, hooks: &mut Hooks<'_>) {
    if !store.on_file {
        return;
    }
    let mut lines = Vec::new();
    let mut emptied = Vec::new();
    for (sid, parked) in store.parked.iter_mut() {
        if store.sid.as_ref() == Some(sid) {
            continue;
        }
        let Some(traveling) = parked.traveling.take() else { continue };
        let mut removed = false;
        for slug in &traveling {
            if parked.line.get(slug).is_some_and(is_armed) {
                parked.line.shift_remove(slug);
                removed = true;
            }
        }
        if removed {
            lines.push((sid.clone(), parked.path.clone(), parked.line.clone()));
        }
        if !parked.line.values().any(is_armed) {
            emptied.push(sid.clone());
        }
    }
    for (sid, path, line) in lines {
        queue_line(store, hooks, &sid, path.as_deref(), line);
    }
    for sid in emptied {
        store.parked.shift_remove(&sid);
    }
}

fn travel(store: &mut Store, hooks: &mut Hooks<'_>, slug: &str) {
    let mut moved = false;
    for (sid, parked) in store.parked.iter_mut() {
        if store.sid.as_ref() == Some(sid) || !parked.line.get(slug).is_some_and(is_armed) {
            continue;
        }
        parked.traveling.get_or_insert_with(HashSet::new).insert(slug.to_string());
        moved = true;
    }
    if moved {
        settle_traveling(store, hooks);
    }
}

fn retry_owed(store: &mut Store, hooks: &mut Hooks<'_>) {
    if store.owed.is_empty() {
        return;
    }
    let owed: Vec<Line> = std::mem::take(&mut store.owed).into_values().collect();
    let mut own = false;
    for Line { sid, path, line } in owed {
        if store.sid.as_ref() == Some(&sid) {
            store.last_written = Written::Owed;
            own = true;
            continue;
        }
        if store.pending.contains_key(&sid) {
            continue;
        }
        let (path, line) = match store.parked.get(&sid) {
            Some(parked) => (parked.path.clone().unwrap_or(path), parked.line.clone()),
            None => (path, line),
        };
        queue_line(store, hooks, &sid, Some(&path), line);
    }
    if own {
        save(store, hooks);
    }
}

fn touch(store: &mut Store, hooks: &mut Hooks<'_>, sid: &str, path: Option<PathBuf>, on_file: bool) {
    let mut forgotten = false;
    let mut armed_here = false;
    if store.sid.as_deref() != Some(sid) {
        let left = store.left_with.take().filter(|(left, _)| store.sid.as_ref() == Some(left)).map(|(_, traveling)| traveling);
        let line = entries(&store.by_slug);
        let mut traveling = HashSet::new();
        let mut dropped = 0;
        let armed: Vec<String> = store.by_slug.iter().filter(|(_, entry)| is_armed(entry)).map(|(slug, _)| slug.clone()).collect();
        for slug in armed {
            if left.as_ref().map_or_else(|| (hooks.wired)(&slug), |left| left.contains(&slug)) {
                traveling.insert(slug);
            } else {
                store.by_slug.shift_remove(&slug);
                dropped += 1;
            }
        }
        let back = store.parked.shift_remove(sid).map(|parked| parked.line).unwrap_or_default();
        for (slug, entry) in back {
            let forgot = store.forgotten_at.get(&slug).copied();
            if is_armed(&entry) && forgot.is_some_and(|at| written(&entry) <= at) && !(hooks.wired)(&slug) {
                forgotten = true;
                continue;
            }
            let mut kept = newer(store.by_slug.get(&slug), entry);
            if is_armed(&kept) && (hooks.latched)(&slug) {
                kept = stopped_entry(now_ms(), kept.get("title"));
            }
            if is_stopped(&kept) {
                (hooks.latch)(&slug);
            }
            store.by_slug.insert(slug, kept);
        }
        let owed: Vec<(String, Value)> = [store.owed.get(sid), store.pending.get(sid)].into_iter().flatten().flat_map(|line| line.line.clone()).collect();
        for (slug, entry) in owed {
            if !is_stopped(&entry) {
                continue;
            }
            let kept = newer(store.by_slug.get(&slug), entry);
            if is_stopped(&kept) {
                (hooks.latch)(&slug);
            }
            store.by_slug.insert(slug, kept);
        }
        if let Some(old) = store.sid.clone() {
            if dropped > 0 || !traveling.is_empty() {
                let traveling = (!traveling.is_empty()).then_some(traveling);
                store.parked.insert(old.clone(), Parked { path: store.path.clone(), line: line.clone(), traveling });
                while store.parked.len() > PARKED_MAX {
                    let Some((evicted, parked)) = store.parked.shift_remove_index(0) else { break };
                    let at = now_ms();
                    let travelled = parked.traveling.unwrap_or_default();
                    let mut kept = Map::new();
                    for (slug, entry) in parked.line {
                        if !is_armed(&entry) {
                            kept.insert(slug, entry);
                        } else if !travelled.contains(&slug) {
                            let stopped = stopped_entry(at, entry.get("title"));
                            kept.insert(slug, stopped);
                        }
                    }
                    queue_foreign(store, &evicted, parked.path, kept);
                }
            }
            if store.wrote_current && store.last_written == Written::Owed {
                let path = store.path.clone();
                queue_foreign(store, &old, path, line);
            }
        }
        armed_here = store.by_slug.values().any(is_armed);
        store.sid = Some(sid.to_string());
        store.last_written = if forgotten { Written::Owed } else { Written::Nothing };
        store.wrote_current = false;
        store.pending_restore = None;
        store.torn_stops.clear();
        store.on_file = false;
    }
    store.on_file |= on_file;
    store.path = path;
    settle_traveling(store, hooks);
    retry_owed(store, hooks);
    if armed_here || forgotten {
        save(store, hooks);
    }
}

fn queue_foreign(store: &mut Store, sid: &str, path: Option<PathBuf>, line: Map<String, Value>) {
    let Some(path) = path else { return };
    store.owed.shift_remove(sid);
    store.pending.insert(sid.to_string(), Line { sid: sid.to_string(), path, line });
}

fn leaving(store: &mut Store, hooks: &Hooks<'_>, now_sid: &str) {
    let Some(sid) = store.sid.clone().filter(|sid| sid != now_sid) else {
        store.left_with = None;
        return;
    };
    let traveling = store.by_slug.iter().filter(|(slug, entry)| is_armed(entry) && (hooks.wired)(slug)).map(|(slug, _)| slug.clone()).collect();
    store.left_with = Some((sid, traveling));
}

fn save(store: &mut Store, hooks: &mut Hooks<'_>) {
    settle_traveling(store, hooks);
    let Some(sid) = store.sid.clone() else { return };
    let artifacts = entries(&store.by_slug);
    let print = fingerprint(&artifacts);
    if store.last_written == Written::Print(print.clone()) {
        return;
    }
    if store.last_written == Written::Nothing && store.by_slug.is_empty() {
        store.last_written = Written::Print(print);
        return;
    }
    store.wrote_current = true;
    store.last_written = if (hooks.write)(record_of(&sid, artifacts)) { Written::Print(print) } else { Written::Owed };
}

fn arm_in(store: &mut Store, hooks: &mut Hooks<'_>, slug: &str, title: Option<&str>, background: Option<Map<String, Value>>) {
    let title = title.filter(|title| (1..=TITLE_MAX).contains(&utf16_len(title))).map(|title| json!(title)).or_else(|| store.by_slug.get(slug).and_then(|entry| entry.get("title")).cloned());
    store.forgotten_at.shift_remove(slug);
    let mut entry = Map::new();
    entry.insert("state".into(), json!("armed"));
    entry.insert("writtenAtMs".into(), json!(now_ms()));
    if let Some(title) = title {
        entry.insert("title".into(), title);
    }
    if let Some(holder) = background {
        entry.extend(holder);
    }
    store.by_slug.insert(slug.to_string(), Value::Object(entry));
    travel(store, hooks, slug);
    save(store, hooks);
}

fn stop_in(store: &mut Store, hooks: &mut Hooks<'_>, slug: &str) {
    let title = store.by_slug.get(slug).and_then(|entry| entry.get("title")).cloned();
    store.by_slug.insert(slug.to_string(), stopped_entry(now_ms(), title.as_ref()));
    save(store, hooks);
    let mut lines = Vec::new();
    for (sid, parked) in store.parked.iter_mut() {
        if let Some(entry) = parked.line.get(slug).filter(|entry| is_armed(entry)) {
            let stopped = stopped_entry(now_ms(), entry.get("title"));
            parked.line.insert(slug.to_string(), stopped);
            lines.push((sid.clone(), parked.path.clone(), parked.line.clone()));
        }
    }
    for (sid, path, line) in lines {
        queue_line(store, hooks, &sid, path.as_deref(), line);
    }
}

fn forget_in(store: &mut Store, hooks: &mut Hooks<'_>, slugs: &[String]) {
    let mut removed = false;
    let at = now_ms();
    for slug in slugs {
        removed |= store.by_slug.shift_remove(slug).is_some();
        store.forgotten_at.shift_remove(slug);
        if store.forgotten_at.len() >= FORGOTTEN_MAX {
            store.forgotten_at.shift_remove_index(0);
        }
        store.forgotten_at.insert(slug.clone(), at);
    }
    if removed {
        save(store, hooks);
    }
    let mut lines = Vec::new();
    let mut emptied = Vec::new();
    for (sid, parked) in store.parked.iter_mut() {
        let mut dropped = false;
        for slug in slugs {
            let travelled = parked.traveling.as_mut().is_some_and(|traveling| traveling.contains(slug));
            if travelled && parked.line.get(slug).is_some_and(is_armed) {
                parked.line.shift_remove(slug);
                if let Some(traveling) = parked.traveling.as_mut() {
                    traveling.remove(slug);
                }
                dropped = true;
            }
        }
        if dropped {
            lines.push((sid.clone(), parked.path.clone(), parked.line.clone()));
            if !parked.line.values().any(is_armed) {
                emptied.push(sid.clone());
            }
        }
    }
    for (sid, path, line) in lines {
        queue_line(store, hooks, &sid, path.as_deref(), line);
    }
    for sid in emptied {
        store.parked.shift_remove(&sid);
    }
}

fn newer(held: Option<&Value>, read: Value) -> Value {
    let Some(held) = held else { return read };
    if is_stopped(&read) && !is_stopped(held) && written(&read) >= written(held) {
        return read;
    }
    if is_armed(&read) && is_armed(held) && written(&read) > written(held) {
        return read;
    }
    held.clone()
}

fn seed(store: &mut Store, hooks: &mut Hooks<'_>, restored: Restored) {
    store.torn_stops.extend(restored.torn_stops.iter().cloned());
    let mut lossy = restored.lossy;
    let mut pending = Map::new();
    for (slug, entry) in &restored.records {
        let forgot = store.forgotten_at.get(slug).copied();
        if is_armed(entry) && forgot.is_some_and(|at| written(entry) <= at) && !(hooks.wired)(slug) {
            lossy = true;
            continue;
        }
        let held = store.by_slug.get(slug).cloned();
        if store.torn_stops.contains(slug) && held.as_ref().is_some_and(is_armed) && (hooks.wired)(slug) {
            store.torn_stops.shift_remove(slug);
            pending.insert(slug.clone(), held.unwrap_or_default());
            lossy = true;
            continue;
        }
        let kept = newer(held.as_ref(), entry.clone());
        if is_stopped(&kept) {
            (hooks.latch)(slug);
        }
        store.by_slug.insert(slug.clone(), kept.clone());
        pending.insert(slug.clone(), kept);
    }
    store.pending_restore = Some(pending);
    if store.last_written == Written::Nothing {
        store.last_written = if lossy { Written::Owed } else { Written::Print(fingerprint(&restored.records)) };
    }
    retry_owed(store, hooks);
}

fn take_restored(store: &mut Store, hooks: &mut Hooks<'_>, exclude: Option<&str>) -> Map<String, Value> {
    let mut out = store.pending_restore.take().unwrap_or_default();
    for (slug, entry) in &store.by_slug {
        out.insert(slug.clone(), entry.clone());
    }
    if let Some(exclude) = exclude {
        out.shift_remove(exclude);
    }
    save(store, hooks);
    out
}

fn exit_in(store: &mut Store, hooks: &mut Hooks<'_>, sid: &str, on_file: bool) -> (Vec<Line>, Option<Value>) {
    let current = !store.exit_stamped && store.sid.as_deref() == Some(sid);
    if current && on_file {
        store.on_file = true;
        let unsaved = changed(store, &entries(&store.by_slug));
        if store.wrote_current || unsaved || store.owed.contains_key(sid) || store.pending.contains_key(sid) {
            settle_traveling(store, hooks);
            store.wrote_current = true;
        }
    }
    store.exit_stamped = true;
    let lines = store.owed.drain(..).chain(store.pending.drain(..)).map(|(_, line)| line).collect();
    let stamp = (store.wrote_current && store.sid.as_deref() == Some(sid)).then(|| record_of(sid, entries(&store.by_slug)));
    (lines, stamp)
}

fn torn_tail_entry(record: &Value) -> Value {
    let mut record = record.clone();
    let at = now_ms();
    if let Some(artifacts) = record.get_mut("artifacts").and_then(Value::as_object_mut) {
        for entry in artifacts.values_mut() {
            if is_armed(entry) && entry.get("holder").is_none() {
                *entry = stopped_entry(at, entry.get("title"));
            }
        }
    }
    record
}

fn append_line(line: &Line) -> bool {
    use std::io::{Read, Seek, SeekFrom, Write};
    let record = record_of(&line.sid, line.line.clone());
    let Ok(mut file) = std::fs::OpenOptions::new().read(true).append(true).open(&line.path) else { return false };
    let torn = match file.metadata() {
        Ok(meta) if meta.len() > 0 => {
            let mut last = [0u8; 1];
            file.seek(SeekFrom::End(-1)).and_then(|_| file.read_exact(&mut last)).map_or(true, |_| last[0] != b'\n')
        }
        Ok(_) => false,
        Err(_) => return false,
    };
    let text = if torn { format!("\n{}\n", torn_tail_entry(&record)) } else { format!("{record}\n") };
    file.write_all(text.as_bytes()).and_then(|_| file.flush()).is_ok()
}

fn write_session(record: Value) -> bool {
    let Some(rt) = super::session_runtime() else { return false };
    let mut guard = rt.session.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    match guard.as_mut() {
        Some(session) => {
            session.write_record(record);
            true
        }
        None => false,
    }
}

fn conversation(rt: &Runtime) -> (String, Option<PathBuf>, bool) {
    let sid = crate::feedback::drafts::session_id(rt);
    let path = rt.session.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).as_ref().map(|session| session.path.clone());
    let on_file = path.as_ref().is_some_and(|path| path.is_file());
    (sid, path, on_file)
}

fn with_store<T>(rt: &Runtime, f: impl FnOnce(&mut Store, &mut Hooks<'_>) -> T) -> T {
    let (sid, path, on_file) = conversation(rt);
    let mut current = Vec::new();
    let (out, foreign) = {
        let mut write = |record: Value| {
            current.push(record);
            true
        };
        let wired = |slug: &str| super::super::artifact_autoreact::is_wired(slug);
        let mut hooks = Hooks { wired: &wired, latched: &super::is_stopped, latch: &super::latch_restored_stop, write: &mut write };
        let mut store = lock_store();
        touch(&mut store, &mut hooks, &sid, path, on_file);
        let out = f(&mut store, &mut hooks);
        let foreign: Vec<Line> = store.pending.drain(..).map(|(_, line)| line).collect();
        (out, foreign)
    };
    for record in current {
        if !write_session(record.clone()) {
            let print = record.get("artifacts").and_then(Value::as_object).map(fingerprint);
            let mut store = lock_store();
            if print.is_some_and(|print| store.last_written == Written::Print(print)) {
                store.last_written = Written::Owed;
            }
        }
    }
    for line in foreign {
        if !append_line(&line) {
            let mut store = lock_store();
            if store.owed.len() >= 2 * PARKED_MAX {
                store.owed.shift_remove_index(0);
            }
            store.owed.insert(line.sid.clone(), line);
        }
    }
    out
}

fn background() -> bool {
    crate::runtime_env::var("CLAUDE_CODE_SESSION_KIND").as_deref() == Ok("bg")
}

fn holder_fields() -> Option<Map<String, Value>> {
    if !background() {
        return None;
    }
    let mut holder = Map::new();
    holder.insert("holder".into(), json!("bg"));
    let pid = std::process::id();
    let job = crate::bg_rv::job_id().filter(|job| job.len() == 8 && job.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()));
    if let (Some(job), Some(start)) = (job, crate::platform::process_start(pid)) {
        holder.insert("holderPid".into(), json!(pid));
        holder.insert("holderJob".into(), json!(job));
        holder.insert("holderProcStart".into(), json!(start));
        holder.insert("holderPidSpace".into(), json!(crate::peer::pid_domain().chars().take(160).collect::<String>()));
    }
    Some(holder)
}

pub(crate) fn armed(slug: &str, title: Option<&str>) {
    if super::is_stopped(slug) {
        return;
    }
    let Some(rt) = super::session_runtime() else { return };
    with_store(&rt, |store, hooks| arm_in(store, hooks, slug, title, holder_fields()));
}

pub(crate) fn stopped(slug: &str) {
    let Some(rt) = super::session_runtime() else { return };
    with_store(&rt, |store, hooks| stop_in(store, hooks, slug));
}

pub(crate) fn forget(slugs: &[String]) {
    let Some(rt) = super::session_runtime() else { return };
    with_store(&rt, |store, hooks| forget_in(store, hooks, slugs));
}

pub(crate) fn recorded_state(slug: &str) -> Option<String> {
    let rt = super::session_runtime()?;
    with_store(&rt, |store, _| store.by_slug.get(slug).and_then(state_of).map(str::to_string))
}

pub(crate) fn left_conversation(rt: &Arc<Runtime>) {
    super::note_runtime(rt);
    let (sid, _, _) = conversation(rt);
    let wired = |slug: &str| super::super::artifact_autoreact::is_wired(slug);
    let mut nothing = |_: Value| true;
    let hooks = Hooks { wired: &wired, latched: &super::is_stopped, latch: &super::latch_restored_stop, write: &mut nothing };
    leaving(&mut lock_store(), &hooks, &sid);
    with_store(rt, |store, hooks| save(store, hooks));
}

pub(crate) fn exit_restamp(sid: &str, on_file: bool) -> Option<Value> {
    let wired = |slug: &str| super::super::artifact_autoreact::is_wired(slug);
    let mut nothing = |_: Value| false;
    let mut hooks = Hooks { wired: &wired, latched: &super::is_stopped, latch: &super::latch_restored_stop, write: &mut nothing };
    let (lines, stamp) = exit_in(&mut lock_store(), &mut hooks, sid, on_file);
    for line in &lines {
        append_line(line);
    }
    stamp
}

fn entries_of(value: &Value) -> Option<Vec<(String, Value)>> {
    match value {
        Value::Object(map) => Some(map.iter().map(|(key, value)| (key.clone(), value.clone())).collect()),
        Value::Array(items) => Some(items.iter().enumerate().map(|(index, value)| (index.to_string(), value.clone())).collect()),
        _ => None,
    }
}

fn objectish(value: Option<&Value>) -> bool {
    matches!(value, Some(Value::Object(_) | Value::Array(_)))
}

fn merge(earlier: Value, later: Value) -> Value {
    let Some(newer_entries) = later.get("artifacts").and_then(entries_of) else {
        if objectish(earlier.get("artifacts")) {
            if earlier.get("crossLineMerged") == Some(&Value::Bool(true)) {
                return earlier;
            }
            let mut earlier = earlier;
            earlier["crossLineMerged"] = Value::Bool(true);
            return earlier;
        }
        return later;
    };
    let mut held: Map<String, Value> = newer_entries.into_iter().collect();
    let mut changed = false;
    for (slug, old) in earlier.get("artifacts").and_then(entries_of).unwrap_or_default() {
        if !objectish(Some(&old)) {
            continue;
        }
        let current = held.get(&slug);
        let current_object = objectish(current);
        if !is_stopped(&old) {
            if let Some(current) = current.filter(|current| {
                is_armed(&old)
                    && old.get("holder").is_some()
                    && current_object
                    && is_armed(current)
                    && if current.get("holder").is_none() { written_or_least(current) <= written_or_least(&old) } else { written_or_least(current) < written_or_least(&old) }
            }) {
                let mut taken = current.as_object().cloned().unwrap_or_default();
                taken.shift_remove("holder");
                for field in HOLDER_FIELDS {
                    taken.shift_remove(field);
                }
                taken.insert("writtenAtMs".into(), old["writtenAtMs"].clone());
                taken.insert("holder".into(), old["holder"].clone());
                for field in HOLDER_FIELDS {
                    if let Some(value) = old.get(field) {
                        taken.insert(field.into(), value.clone());
                    }
                }
                held.insert(slug, Value::Object(taken));
                changed = true;
            }
            continue;
        }
        let at = written_or_most(&old);
        let Some(current) = current.filter(|_| current_object) else {
            held.insert(slug, old);
            changed = true;
            continue;
        };
        let replace = if is_stopped(current) {
            at > written_or_most(current)
        } else {
            at >= if is_armed(current) { written_or_least(current) } else { f64::NEG_INFINITY }
        };
        if replace {
            held.insert(slug, old);
            changed = true;
        }
    }
    if !changed && later.get("crossLineMerged").is_none() {
        return later;
    }
    let mut later = later;
    if changed {
        later["crossLineMerged"] = Value::Bool(true);
    }
    later["artifacts"] = Value::Object(held);
    later
}

#[derive(Debug, Default)]
pub(super) struct Restored {
    records: Map<String, Value>,
    lossy: bool,
    torn_stops: Vec<String>,
}

fn slug_ok(slug: &str) -> bool {
    super::is_slug(slug)
}

fn parse_entry(entry: &Value) -> Option<Map<String, Value>> {
    let map = entry.as_object()?;
    let state = map.get("state").and_then(Value::as_str).filter(|state| matches!(*state, "armed" | "stopped"))?;
    let at = map.get("writtenAtMs").filter(|at| at.is_number())?;
    let title = match map.get("title") {
        None => None,
        Some(Value::String(title)) if (1..=TITLE_MAX).contains(&utf16_len(title)) => Some(title.clone()),
        Some(_) => return None,
    };
    let holder = match map.get("holder") {
        None => false,
        Some(Value::String(_)) => true,
        Some(_) => return None,
    };
    let text_within = |key: &str, max: usize| map.get(key).and_then(Value::as_str).filter(|text| (1..=max).contains(&utf16_len(text))).map(|text| json!(text));
    let mut out = Map::new();
    out.insert("state".into(), json!(state));
    out.insert("writtenAtMs".into(), at.clone());
    if let Some(title) = title {
        out.insert("title".into(), json!(title));
    }
    if holder {
        out.insert("holder".into(), json!("bg"));
        let pid = map.get("holderPid").filter(|pid| pid.as_u64().is_some_and(|pid| pid > 0) || pid.as_f64().is_some_and(|pid| pid > 0.0 && pid.fract() == 0.0)).cloned();
        let job = map.get("holderJob").and_then(Value::as_str).filter(|job| job.len() == 8 && job.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))).map(|job| json!(job));
        let start = text_within("holderProcStart", 64);
        let start_ft = text_within("holderProcStartFt", 64);
        let space = text_within("holderPidSpace", 160);
        if let (Some(pid), Some(job), Some(space)) = (pid, job, space) {
            if start.is_some() || start_ft.is_some() {
                out.insert("holderPid".into(), pid);
                out.insert("holderJob".into(), job);
                if let Some(start) = start {
                    out.insert("holderProcStart".into(), start);
                }
                if let Some(start_ft) = start_ft {
                    out.insert("holderProcStartFt".into(), start_ft);
                }
                out.insert("holderPidSpace".into(), space);
            }
        }
    }
    Some(out)
}

fn parse(record: &Value, sid: &str) -> Option<Restored> {
    let envelope = record.as_object()?;
    if envelope.get("type").and_then(Value::as_str) != Some(RECORD) || envelope.get("v").and_then(Value::as_f64) != Some(1.0) {
        return None;
    }
    let artifacts = envelope.get("artifacts").and_then(Value::as_object)?;
    if envelope.get("sessionId").and_then(Value::as_str)? != sid {
        return None;
    }
    let mut out = Restored::default();
    out.lossy = envelope.get("crossLineMerged") == Some(&Value::Bool(true));
    let torn = envelope.get("tailTorn") == Some(&Value::Bool(true));
    out.lossy |= torn;
    let mut seen = 0;
    let mut armed = 0;
    for (slug, entry) in artifacts {
        seen += 1;
        if seen > 2 * KEEP {
            out.lossy = true;
            break;
        }
        let parsed = parse_entry(entry);
        if !slug_ok(slug) {
            out.lossy = true;
            continue;
        }
        let Some(parsed) = parsed else {
            out.lossy = true;
            if entry.as_object().is_some_and(|entry| entry.get("state").and_then(Value::as_str) == Some("stopped")) {
                out.records.insert(slug.clone(), stopped_entry(now_ms(), None));
            }
            continue;
        };
        let armed_entry = parsed.get("state").and_then(Value::as_str) == Some("armed");
        if torn && armed_entry && !parsed.contains_key("holder") {
            out.records.insert(slug.clone(), stopped_entry(now_ms(), parsed.get("title")));
            out.torn_stops.push(slug.clone());
            continue;
        }
        if armed_entry {
            armed += 1;
            if armed > KEEP {
                out.lossy = true;
                continue;
            }
        }
        let mut kept = parsed;
        if torn {
            for field in HOLDER_FIELDS {
                kept.shift_remove(field);
            }
        }
        out.records.insert(slug.clone(), Value::Object(kept));
    }
    Some(out)
}

pub(super) fn restore_rows<'a>(sid: &str, rows: impl IntoIterator<Item = &'a Value>) -> Option<Restored> {
    let mut merged: Option<Value> = None;
    for row in rows {
        if row.get("type").and_then(Value::as_str) != Some(RECORD) || row.get("sessionId").and_then(Value::as_str) != Some(sid) {
            continue;
        }
        merged = Some(match merged {
            None => row.clone(),
            Some(earlier) => merge(earlier, row.clone()),
        });
    }
    parse(&merged?, sid)
}

#[derive(Clone, Debug, PartialEq)]
pub(super) enum Holders {
    None,
    Unknown,
    Live { holder: Value, others: usize },
}

fn background_kind(record: &Value) -> bool {
    record.get("kind").is_some_and(|kind| kind.as_str() != Some("interactive"))
}

pub(super) fn probe(records: &[Value], sid: &str, self_pid: u64, running: &dyn Fn(u64) -> bool, same: &dyn Fn(u64, &str) -> Option<bool>) -> Holders {
    let (live, unproven) = live_records(records, sid, self_pid, running, same);
    match live.first() {
        Some(holder) => Holders::Live { holder: holder.clone(), others: live.len() - 1 },
        None if unproven => Holders::Unknown,
        None => Holders::None,
    }
}

fn live_records(records: &[Value], sid: &str, self_pid: u64, running: &dyn Fn(u64) -> bool, same: &dyn Fn(u64, &str) -> Option<bool>) -> (Vec<Value>, bool) {
    let mut unproven = false;
    let mut live: Vec<&Value> = Vec::new();
    for record in records {
        let Some(pid) = record.get("pid").and_then(Value::as_u64) else { continue };
        if record.get("sessionId").and_then(Value::as_str) != Some(sid) || pid == self_pid || record.get("parkedJobId").is_some() {
            continue;
        }
        if !running(pid) {
            continue;
        }
        let Some(start) = record.get("procStartFt").or_else(|| record.get("procStart")).and_then(Value::as_str) else {
            unproven = true;
            continue;
        };
        match same(pid, start) {
            Some(true) => live.push(record),
            Some(false) => {}
            None => unproven = true,
        }
    }
    let updated = |record: &Value| record.get("statusUpdatedAt").and_then(Value::as_f64).unwrap_or(0.0);
    live.sort_by(|a, b| background_kind(b).cmp(&background_kind(a)).then_with(|| updated(b).partial_cmp(&updated(a)).unwrap_or(std::cmp::Ordering::Equal)));
    (live.into_iter().cloned().collect(), unproven)
}

pub(super) fn registry() -> Vec<Value> {
    let Ok(entries) = std::fs::read_dir(crate::config::config_dir().join("sessions")) else { return Vec::new() };
    entries
        .flatten()
        .filter(|entry| entry.path().extension().and_then(|ext| ext.to_str()) == Some("json"))
        .filter_map(|entry| std::fs::read_to_string(entry.path()).ok())
        .filter_map(|text| serde_json::from_str::<Value>(&text).ok())
        .filter(Value::is_object)
        .collect()
}

fn probe_registry(sid: &str) -> Holders {
    let running = |pid: u64| i32::try_from(pid).is_ok_and(|pid| pid > 0 && crate::platform::process_exists(pid));
    let same = |pid: u64, start: &str| u32::try_from(pid).ok().and_then(crate::platform::process_start).map(|now| now == start);
    probe(&registry(), sid, u64::from(std::process::id()), &running, &same)
}

pub(super) fn registry_holders(sid: &str) -> (Vec<Value>, bool) {
    let running = |pid: u64| i32::try_from(pid).is_ok_and(|pid| pid > 0 && crate::platform::process_exists(pid));
    let same = |pid: u64, start: &str| u32::try_from(pid).ok().and_then(crate::platform::process_start).map(|now| now == start);
    live_records(&registry(), sid, u64::from(std::process::id()), &running, &same)
}

pub(super) struct Place {
    place: String,
    surface: &'static str,
    others: usize,
}

fn tmux_pane(record: &Value) -> Option<&str> {
    static PANE: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"^[A-Za-z0-9_.-]{1,64}:@?\d{1,6}\.%?\d{1,6}$").unwrap());
    record.get("tmux").and_then(Value::as_str).filter(|pane| PANE.is_match(pane))
}

fn surface(record: &Value) -> &'static str {
    if background_kind(record) {
        return "background";
    }
    match record.get("entrypoint").and_then(Value::as_str) {
        Some("claude-desktop" | "claude-desktop-3p" | "local-agent") => "desktop",
        Some("claude-vscode") => "vscode",
        _ if tmux_pane(record).is_some() => "tmux",
        _ => "terminal",
    }
}

fn controls() -> &'static regex::Regex {
    static CONTROLS: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"[\p{Cc}\p{Cf}\u{2028}\u{2029}]+").unwrap());
    &CONTROLS
}

fn utf16_head(text: &str, max: usize) -> String {
    let mut used = 0;
    text.chars().take_while(|ch| {
        used += ch.len_utf16();
        used <= max
    }).collect()
}

fn utf16_tail(text: &str, max: usize) -> String {
    let mut used = 0;
    let mut tail: Vec<char> = text.chars().rev().take_while(|ch| {
        used += ch.len_utf16();
        used <= max
    }).collect();
    tail.reverse();
    tail.into_iter().collect()
}

fn one_line(text: &str) -> String {
    let head: String = text.trim().chars().take(200).collect();
    let mut out = String::new();
    let mut last = 0;
    for run in controls().find_iter(&head) {
        out.push_str(&head[last..run.start()]);
        let chars: Vec<char> = run.as_str().chars().collect();
        let all_format = chars.iter().all(|ch| format_char(*ch));
        let joiner = chars.iter().copied().find(|ch| matches!(ch, '\u{200C}' | '\u{200D}')).filter(|_| all_format);
        let before = head[..run.start()].chars().next_back();
        let after = head[run.end()..].chars().next();
        let wide = |ch: Option<char>| ch.is_some_and(|ch| !ch.is_ascii() && !ch.is_whitespace());
        match joiner {
            Some(joiner) if wide(before) || wide(after) => out.push(joiner),
            _ => out.push(' '),
        }
        last = run.end();
    }
    out.push_str(&head[last..]);
    out.trim().to_string()
}

pub(super) fn format_char(ch: char) -> bool {
    static FORMAT: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"^\p{Cf}$").unwrap());
    let mut buf = [0u8; 4];
    FORMAT.is_match(ch.encode_utf8(&mut buf))
}

fn tilde(path: &str) -> String {
    let Some(home) = crate::platform::home_dir().map(|home| home.to_string_lossy().into_owned()) else { return path.to_string() };
    if path == home {
        return "~".to_string();
    }
    match path.strip_prefix(&format!("{home}/")) {
        Some(rest) => format!("~/{rest}"),
        None => path.to_string(),
    }
}

fn age(at: Option<f64>, now: i64) -> Option<i64> {
    let gap = now - at? as i64;
    (gap > 0 && gap <= AGE_CAP_MS).then_some(gap)
}

pub(super) fn place(record: &Value, now: i64) -> String {
    let text = |key: &str| record.get(key).and_then(Value::as_str);
    let named = record.get("nameSource").is_none() || matches!(text("nameSource"), Some("user" | "peer"));
    let name = match text("name") {
        Some(name) if named => {
            let line: String = one_line(&utf16_head(name, 512)).chars().map(|ch| if "\"\u{201C}\u{201D}\u{201E}\u{201F}\u{2033}\u{2036}\u{FF02}".contains(ch) { '\'' } else { ch }).collect();
            crate::tui::truncate_width(&line, 40)
        }
        _ => String::new(),
    };
    let cwd = match text("cwd") {
        Some(cwd) if cwd != "?" => {
            let shown = controls().replace_all(&tilde(&utf16_tail(cwd, 512)), " ").into_owned();
            let shown: String = shown.chars().filter(|ch| !"\"\u{201C}\u{201D}\u{201E}\u{201F}\u{2033}\u{2036}\u{FF02}(),".contains(*ch)).collect();
            crate::tui::truncate_path(shown.trim(), 48)
        }
        _ => String::new(),
    };
    let quoted = if name.is_empty() { String::new() } else { format!("\"{name}\"") };
    let idle = if text("status") == Some("idle") { age(record.get("statusUpdatedAt").and_then(Value::as_f64), now) } else { None };
    let open = age(record.get("startedAt").and_then(Value::as_f64), now);
    let since = match (idle, open) {
        (Some(idle), _) if idle >= 60_000 => format!("idle for {}", crate::goal::most_significant(idle as u64)),
        (_, Some(open)) if open >= 60_000 => format!("open for {}", crate::goal::most_significant(open as u64)),
        _ => String::new(),
    };
    let detail = |parts: &[&str]| {
        let parts: Vec<&str> = parts.iter().copied().filter(|part| !part.is_empty()).collect();
        if parts.is_empty() { String::new() } else { format!(" ({})", parts.join(", ")) }
    };
    match surface(record) {
        "background" => format!("a background agent{}", detail(&[&quoted, &cwd, &since])),
        "desktop" => format!("the Claude Desktop app{}", detail(&[&quoted, &since])),
        "vscode" => format!("VS Code{}", detail(&[&quoted, &cwd, &since])),
        "tmux" => format!("tmux pane {}{}", tmux_pane(record).unwrap_or_default(), detail(&[&quoted, &cwd, &since])),
        _ => format!("another terminal{}", detail(&[&quoted, &cwd, &since])),
    }
}

fn place_of(holder: &Value, others: usize, now: i64) -> Place {
    Place { place: place(holder, now), surface: surface(holder), others }
}

use crate::util::plural_s as plural;

fn where_open(live: Option<&Place>) -> String {
    match live {
        Some(live) if live.others > 0 => format!("{} and {} other {}", live.place, live.others, plural(live.others, "session")),
        Some(live) => live.place.clone(),
        None => "another session on this machine".to_string(),
    }
}

fn move_advice(live: Option<&Place>, job_stamped: bool) -> String {
    let others = live.map_or(0, |live| live.others);
    if live.is_some_and(|live| live.surface == "background") {
        let close = if others > 0 { format!(" and close the other {}", plural(others, "session")) } else { String::new() };
        return format!("Stop it with `claude agents`{close}, then publish the Artifact again here to turn them back on.");
    }
    let close = if others > 0 { "Close those sessions" } else { "Close that session" };
    let keep = if others > 0 { "keep using them there" } else { "keep using it there" };
    if job_stamped {
        format!("{close}, then publish the Artifact again here to move the replies.")
    } else {
        format!("{close} and resume again here to move the replies, or {keep}.")
    }
}

fn not_resumed(url: &str, why: &str, background: bool) -> String {
    let again = if background { "Open this session and publish the Artifact again" } else { "Publish the Artifact again" };
    format!("Artifact comment monitor for {url} didn't resume: {why}. {again} to turn automatic replies back on.")
}

pub(super) fn carried_text(url: &str, reason: &str, background: bool, live: Option<&Place>, job_stamped: bool) -> String {
    let watch_again = if background { "Open this session and ask Claude to watch it again" } else { "Ask Claude to watch it again" };
    match reason {
        "auto_replies_disabled" => format!("Artifact comment monitor for {url} didn't resume: automatic replies are turned off in this session."),
        "stop_latched" => format!("Artifact comment monitor for {url} is still off \u{2014} watching this Artifact was stopped earlier in this session. {watch_again}; automatic replies resume with the next publish after that."),
        "stale_handoff" => not_resumed(url, "this session was in the background too long", background),
        "consent_not_carried" => not_resumed(url, "automatic replies aren't carried over from the session before", background),
        "comments_unavailable" => not_resumed(url, "comments aren't available in this session", background),
        "recorded_stop" => format!("Automatic replies for {url} are still off \u{2014} they were stopped last time. {watch_again}; replies come back with the next publish after that."),
        "record_incomplete" => format!("Automatic replies for {url} were not resumed: this conversation's saved watch state was incomplete. {watch_again}; replies come back with the next publish after that."),
        "not_editor" => format!("Artifact comment monitor for {url} didn't resume: only a publisher's earlier decision carries across a resume or a handoff, and this account can't publish to that Artifact, so it cannot reply to its comments automatically from here."),
        "holder_unknown" => format!(
            "Artifact comment monitor for {url} didn't resume its automatic replies: this session couldn't confirm that no other session of this conversation is already replying for it. If no other session is running, {} to turn them back on.",
            if background { "open this session and publish the Artifact again" } else { "publish the Artifact again here" }
        ),
        "arm_in_flight" => format!("Automatic replies for {url} are still starting up; /tasks will show whether they came back."),
        "held_by_live_session" => format!(
            "Artifact comment monitor for {url} didn't resume its automatic replies here: this conversation is also open in {}, which may already be replying to this Artifact's comments. {}",
            where_open(live),
            move_advice(live, job_stamped)
        ),
        "held_by_job" => format!("Artifact comment monitor for {url} didn't resume its automatic replies here: they were last turned on from a background agent of this conversation, which keeps them while it runs (see `claude agents`). If that agent has ended, publish the Artifact again here to turn them back on."),
        "other_org" => format!(
            "Artifact comment monitor for {url} didn't resume: this artifact is in another organization. If it's one of yours, run /login and sign in there, then {} to turn automatic replies back on. If it's in an account whose data you moved, look in your artifacts for a copy.",
            if background { "open this session and publish it again" } else { "publish it again here" }
        ),
        "public_outside_org" => format!("Artifact comment monitor for {url} didn't resume: this is a public Artifact from outside your organization. It can be read here, but its comments can't be watched from this account."),
        "no_subscription_token" => format!("Artifact comment monitor for {url} didn't resume: this artifact can't be watched from this account."),
        "org_policy" => format!("Artifact comment monitor for {url} didn't resume: watching this artifact is disabled by your organization's policy."),
        "watch_cap" | "watch_cap_reconnect" => format!(
            "Artifact comment monitor for {url} didn't resume: this session can watch at most {} artifacts at once. {} to turn automatic replies back on. If that's refused too, ask Claude to stop watching one first.",
            super::WATCH_CAP,
            if background { "Open this session and publish the artifact again" } else { "Publish the artifact again" }
        ),
        _ => not_resumed(url, "it couldn't restart in this session", background),
    }
}

fn notice_level(reason: &str) -> bool {
    !matches!(reason, "stop_latched" | "recorded_stop" | "arm_in_flight")
}

pub(super) fn recorded_text(urls: &[String], reason: &str) -> String {
    let lead = not_resumed_for(urls);
    if reason == "watch_cap" {
        format!("{lead}: this session can watch at most {} artifacts at once. Publish one of these again to turn its replies back on. If that's refused too, ask Claude to stop watching one first.", super::WATCH_CAP)
    } else {
        format!("{lead}. Ask Claude to watch one of these, or publish it again, to turn its replies back on.")
    }
}

pub(super) struct Resume<'a> {
    pub records: Option<&'a Map<String, Value>>,
    pub allowed: bool,
    pub holders: Option<Holders>,
    pub torn_stops: &'a HashSet<String>,
    pub freed: &'a HashSet<String>,
    pub auto_replies_on: bool,
    pub comments_on: bool,
    pub tool: bool,
    pub background: bool,
    pub now: i64,
}

#[derive(Debug, Default, PartialEq)]
pub(super) struct Plan {
    pub notices: Vec<(String, bool)>,
    pub rearm: Vec<(String, Option<String>)>,
    pub plain: Option<String>,
}

fn url(slug: &str) -> String {
    crate::tools::artifact::artifact_url(slug)
}

fn others_armed(records: &Map<String, Value>, target: Option<&str>) -> Vec<String> {
    let mut rows: Vec<(&String, &Value)> = records.iter().filter(|(slug, entry)| is_armed(entry) && entry.get("holder").is_none() && Some(slug.as_str()) != target).collect();
    rows.sort_by(|(_, a), (_, b)| written(b).partial_cmp(&written(a)).unwrap_or(std::cmp::Ordering::Equal));
    rows.into_iter().map(|(slug, _)| slug.clone()).collect()
}

fn target(records: &Map<String, Value>) -> Option<String> {
    let mut best: Option<(&String, &Value)> = None;
    for (slug, entry) in records {
        if is_armed(entry) && entry.get("holder").is_none() && slug_ok(slug) && best.is_none_or(|(_, held)| written(entry) > written(held)) {
            best = Some((slug, entry));
        }
    }
    best.map(|(slug, _)| slug.clone())
}

pub(super) fn plan(resume: &Resume<'_>) -> Plan {
    let mut plan = Plan::default();
    let Some(records) = resume.records else { return plan };
    let target = target(records);
    let say = |plan: &mut Plan, slug: &str, reason: &str, live: Option<&Place>| {
        plan.notices.push((carried_text(&url(slug), reason, resume.background, live, false), notice_level(reason)));
    };
    if !resume.allowed {
        if let Some(target) = &target {
            say(&mut plan, target.as_str(), "holder_unknown", None);
        }
        let rest: Vec<String> = others_armed(records, target.as_deref()).iter().map(|slug| url(slug)).collect();
        if !rest.is_empty() {
            plan.notices.push((recorded_text(&rest, "unprovable"), false));
        }
        return plan;
    }
    let holders = resume.holders.clone().unwrap_or(Holders::Unknown);
    let live = match &holders {
        Holders::Live { holder, others } => Some(place_of(holder, *others, resume.now)),
        _ => None,
    };
    let asked = matches!(holders, Holders::None) || !resume.freed.is_empty();
    let unavailable = if !resume.tool || !(asked && resume.comments_on) {
        Some("comments_unavailable")
    } else if !resume.auto_replies_on {
        Some("auto_replies_disabled")
    } else {
        None
    };
    let rearm_others = |plan: &mut Plan, target_armed: bool| {
        for slug in resume.torn_stops {
            if Some(slug) != target.as_ref() && records.get(slug).is_some_and(is_stopped) {
                say(plan, slug.as_str(), "record_incomplete", None);
            }
        }
        if matches!(holders, Holders::Live { .. }) && resume.freed.is_empty() {
            return;
        }
        let live = matches!(holders, Holders::Live { .. });
        let rest: Vec<String> = others_armed(records, target.as_deref()).into_iter().filter(|slug| slug_ok(slug) && (!live || resume.freed.contains(slug))).collect();
        let armable = (matches!(holders, Holders::None) || live) && unavailable.is_none();
        let room = if armable { super::WATCH_CAP.saturating_sub(usize::from(target_armed)) } else { 0 };
        let kept = rest.len().min(room);
        if rest.len() > kept {
            let urls: Vec<String> = rest[kept..].iter().map(|slug| url(slug)).collect();
            plan.notices.push((recorded_text(&urls, if armable { "watch_cap" } else { "unprovable" }), false));
        }
        for slug in &rest[..kept] {
            plan.rearm.push((slug.clone(), records.get(slug).and_then(|entry| entry.get("title")).and_then(Value::as_str).map(str::to_string)));
        }
    };
    let Some(target) = target.clone() else {
        rearm_others(&mut plan, false);
        return plan;
    };
    let reason = match &holders {
        Holders::Live { .. } if resume.freed.contains(&target) => unavailable,
        Holders::Live { .. } => Some("held_by_live_session"),
        Holders::Unknown => Some("holder_unknown"),
        Holders::None => unavailable,
    };
    match reason {
        Some(reason) => {
            say(&mut plan, target.as_str(), reason, live.as_ref());
            plan.plain = Some(target.clone());
        }
        None => plan.rearm.push((target.clone(), records.get(&target).and_then(|entry| entry.get("title")).and_then(Value::as_str).map(str::to_string))),
    }
    rearm_others(&mut plan, true);
    plan
}

static NOTICES: Mutex<Vec<(String, bool)>> = Mutex::new(Vec::new());

pub(crate) fn take_notices() -> Vec<(String, bool)> {
    std::mem::take(&mut *NOTICES.lock().unwrap_or_else(|poisoned| poisoned.into_inner()))
}

fn notify(notices: impl IntoIterator<Item = (String, bool)>) {
    NOTICES.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).extend(notices);
}

pub(super) fn notify_row(text: String) {
    notify([(text, false)]);
}

fn whole_tool_ruled(rt: &Runtime) -> bool {
    let policy = rt.policy.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    policy.deny.iter().chain(policy.ask.iter()).any(|rule| rule.denies_entire_tool(crate::tools::artifact::NAME))
}

async fn rearm_one(rt: &Arc<Runtime>, slug: String, title: Option<String>, background: bool) -> bool {
    let url = url(&slug);
    let say = |reason: &str| notify([(carried_text(&url, reason, background, None, false), notice_level(reason))]);
    let Ok(link) = crate::tools::artifact::Link::current() else {
        say("boot_failed");
        return false;
    };
    let arm = super::Arm { slug: slug.clone(), url: url.clone(), explicit: false, armed_via: "session_resume", announce: false, stop_latched: super::is_stopped(&slug), wire: true, require_editor: true };
    let outcome = super::subscribe(rt, link, arm).await;
    match outcome.get("outcome").and_then(Value::as_str) {
        Some("skipped") => match outcome.get("reason").and_then(Value::as_str).unwrap_or_default() {
            "cancelled" => {}
            reason => say(reason),
        },
        Some("armed") if outcome.get("degraded").is_some() => say("not_editor"),
        Some("armed") => {
            if super::super::artifact_autoreact::enabled() {
                armed(&slug, title.as_deref());
            }
            return true;
        }
        Some("already_watching") if outcome.get("taskId").is_none() => say("arm_in_flight"),
        _ => {}
    }
    false
}

pub(crate) fn rearm_on_resume(rt: &Arc<Runtime>, tool: bool) {
    super::note_runtime(rt);
    let sid = crate::feedback::drafts::session_id(rt);
    let rows = rt.session.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).as_ref().map(|session| crate::session::shared_rows(&session.path)).unwrap_or_default();
    let (records, torn) = with_store(rt, |store, hooks| {
        if let Some(restored) = restore_rows(&sid, &*rows) {
            seed(store, hooks, restored);
        }
        (take_restored(store, hooks, None), store.torn_stops.iter().cloned().collect::<HashSet<String>>())
    });
    if records.is_empty() {
        return;
    }
    let background = background();
    let rt = rt.clone();
    tokio::spawn(async move {
        let allowed = tool && crate::tools::artifact::enabled() && !whole_tool_ruled(&rt);
        let records = (!background).then_some(records);
        let any_armed = records.as_ref().is_some_and(|records| records.values().any(is_armed));
        let holders = if allowed && any_armed {
            let sid = sid.clone();
            tokio::task::spawn_blocking(move || probe_registry(&sid)).await.ok()
        } else {
            None
        };
        let takeover = match (&holders, &records) {
            (Some(Holders::Live { .. }), Some(records)) if rt.interactive && !background => {
                let asked = takeover_slugs(records);
                if asked.is_empty() {
                    None
                } else if tool && super::super::artifact_def::GATES.comments && super::super::artifact_autoreact::enabled() {
                    let lookup = sid.clone();
                    let (holders, unproven) = tokio::task::spawn_blocking(move || registry_holders(&lookup)).await.unwrap_or_default();
                    let env = super::reply_yield::Env::session();
                    let ask = super::reply_yield::Ask { holders: &holders, holders_incomplete: unproven, slugs: asked, reason: "resume", already_replying: false, claim: None };
                    let takeover = super::reply_yield::request(&env, ask).await;
                    crate::skills::debug_log_line(&format!("[frame-live] resume takeover: {}", takeover.kind));
                    if crate::feedback::drafts::session_id(&rt) != sid {
                        takeover.undo(None);
                        return;
                    }
                    Some(takeover)
                } else {
                    None
                }
            }
            _ => None,
        };
        let freed: HashSet<String> = takeover.as_ref().map(|takeover| takeover.armable.clone()).unwrap_or_default();
        let plan = plan(&Resume {
            records: records.as_ref(),
            allowed,
            holders,
            torn_stops: &torn,
            freed: &freed,
            auto_replies_on: super::super::artifact_autoreact::enabled(),
            comments_on: super::super::artifact_def::GATES.comments,
            tool,
            background,
            now: chrono::Utc::now().timestamp_millis(),
        });
        notify(plan.notices);
        let mut kept = HashSet::new();
        for (slug, title) in plan.rearm {
            if rearm_one(&rt, slug.clone(), title, background).await {
                kept.insert(slug);
            }
        }
        if let Some(takeover) = &takeover {
            let back: HashSet<String> = freed.difference(&kept).cloned().collect();
            if !back.is_empty() {
                takeover.undo(Some(&back));
            }
        }
        if let Some(slug) = plan.plain {
            if let Ok(link) = crate::tools::artifact::Link::current() {
                let arm = super::Arm { url: url(&slug), stop_latched: super::is_stopped(&slug), slug, explicit: false, armed_via: "session_resume", announce: false, wire: false, require_editor: false };
                super::subscribe(&rt, link, arm).await;
            }
        }
    });
}

fn takeover_slugs(records: &Map<String, Value>) -> Vec<String> {
    let target = target(records);
    let mut armed: Vec<(&String, &Value)> = records.iter().filter(|(slug, entry)| is_armed(entry) && entry.get("holder").is_none() && slug_ok(slug)).collect();
    armed.sort_by(|(a_slug, a), (b_slug, b)| {
        let first = |slug: &String| Some(slug) == target.as_ref();
        first(b_slug).cmp(&first(a_slug)).then_with(|| written(b).partial_cmp(&written(a)).unwrap_or(std::cmp::Ordering::Equal))
    });
    armed.into_iter().take(super::WATCH_CAP).map(|(slug, _)| slug.clone()).collect()
}

pub(crate) fn switched_to(rt: &Arc<Runtime>, rows: &[Value]) -> Vec<(String, bool)> {
    left_conversation(rt);
    let (sid, _, _) = conversation(rt);
    let (records, torn) = with_store(rt, |store, hooks| {
        if let Some(restored) = restore_rows(&sid, rows) {
            seed(store, hooks, restored);
        }
        let torn: Vec<String> = store.torn_stops.iter().cloned().collect();
        (take_restored(store, hooks, None), torn)
    });
    let unwired: Vec<String> = others_armed(&records, None).into_iter().filter(|slug| !super::super::artifact_autoreact::is_wired(slug)).collect();
    let holders = if unwired.is_empty() { Holders::None } else { probe_registry(&sid) };
    switch_notices(&torn, &unwired, &holders, chrono::Utc::now().timestamp_millis())
}

pub(super) fn switch_notices(torn: &[String], unwired: &[String], holders: &Holders, now: i64) -> Vec<(String, bool)> {
    let mut notices = Vec::new();
    if !torn.is_empty() {
        let urls: Vec<String> = torn.iter().map(|slug| url(slug)).collect();
        notices.push((format!("{}: this conversation's saved watch state was incomplete. Ask Claude to watch one of these; replies come back with the next publish after that.", not_resumed_for(&urls)), true));
    }
    if unwired.is_empty() {
        return notices;
    }
    let urls: Vec<String> = unwired.iter().map(|slug| url(slug)).collect();
    let text = match holders {
        Holders::Live { holder, others } => held_text(&urls, Some(&place_of(holder, *others, now))),
        _ => format!("{} \u{2014} switching conversations inside a session doesn't bring comment monitors back. Publish the Artifact again, or ask Claude to watch it, to turn its replies back on.", not_resumed_for(&urls)),
    };
    notices.push((text, false));
    notices
}

fn not_resumed_for(urls: &[String]) -> String {
    let shown = &urls[..urls.len().min(2)];
    let more = urls.len() - shown.len();
    format!("Automatic replies were not resumed for {}{}", shown.join(", "), if more > 0 { format!(" and {more} more") } else { String::new() })
}

fn held_text(urls: &[String], live: Option<&Place>) -> String {
    let others = live.map_or(0, |live| live.others);
    let open = match live {
        Some(_) => format!("it is also open in {}", where_open(live)),
        None => "another live session of it is running".to_string(),
    };
    let doubled = if others > 0 {
        "If one of those sessions holds these monitors, replies continue there, and publishing again here while it does would make two sessions reply"
    } else {
        "If that session holds these monitors, replies continue there, and publishing again here while it does would make both sessions reply"
    };
    let close = if live.is_some_and(|live| live.surface == "background") {
        let more = if others > 0 { format!(" and close the other {}", plural(others, "session")) } else { String::new() };
        format!("stop that agent with `claude agents`{more}")
    } else if others > 0 {
        "close those sessions".to_string()
    } else {
        "close that session".to_string()
    };
    format!("{} in this conversation \u{2014} {open}. {doubled}; {close} first, then publish the Artifact again here to move them.", not_resumed_for(urls))
}

#[cfg(test)]
#[path = "artifact_monitor_tests.rs"]
mod tests;
