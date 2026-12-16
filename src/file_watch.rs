use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant, SystemTime};

use parking_lot::{Mutex, MutexGuard};

use serde_json::{json, Value};

use crate::hooks::{HookEvent, HookRunner, SessionFields};

const POLL: Duration = Duration::from_millis(200);
const STABLE: Duration = Duration::from_millis(500);

type SessionSource = Arc<dyn Fn() -> SessionFields + Send + Sync>;

#[derive(Default)]
struct Watcher {
    initialized: bool,
    base: PathBuf,
    cwd: PathBuf,
    asked: Vec<String>,
    asked_sorted: Vec<String>,
    generation: u64,
    runner: Option<Arc<HookRunner>>,
    session: Option<SessionSource>,
}

static WATCHER: LazyLock<Mutex<Watcher>> = LazyLock::new(Mutex::default);

fn watcher() -> MutexGuard<'static, Watcher> {
    WATCHER.lock()
}

static NOTIFIER: AtomicBool = AtomicBool::new(false);
static NOTICES: Mutex<Vec<(String, bool)>> = Mutex::new(Vec::new());

pub fn attach_notifier(on: bool) {
    NOTIFIER.store(on, Ordering::SeqCst);
    if !on {
        NOTICES.lock().clear();
    }
}

pub fn take_notices() -> Vec<(String, bool)> {
    std::mem::take(&mut *NOTICES.lock())
}

pub(crate) fn notify(text: String, error: bool) {
    if NOTIFIER.load(Ordering::SeqCst) {
        NOTICES.lock().push((text, error));
        crate::tui::wake();
    }
}

pub fn initialize(cwd: &Path, runner: Arc<HookRunner>, session: impl Fn() -> SessionFields + Send + Sync + 'static) {
    let mut state = watcher();
    if state.initialized {
        return;
    }
    state.initialized = true;
    state.base = cwd.to_path_buf();
    state.cwd = cwd.to_path_buf();
    state.runner = Some(runner);
    state.session = Some(Arc::new(session));
    let paths = watch_paths(&state);
    if !paths.is_empty() {
        start(&mut state, paths);
    }
}

pub fn update_watch_paths(paths: Vec<String>) {
    let mut state = watcher();
    if !state.initialized {
        return;
    }
    let mut sorted = paths.clone();
    sorted.sort();
    if sorted == state.asked_sorted {
        return;
    }
    state.asked = paths;
    state.asked_sorted = sorted;
    restart(&mut state);
}

pub async fn on_cwd_changed(old: PathBuf, new: PathBuf) {
    if old == new {
        return;
    }
    let session = {
        let mut state = watcher();
        state.cwd = new.clone();
        let Some(runner) = state.runner.clone() else { return };
        if !runner.watch_config().0 {
            return;
        }
        state.base = new.clone();
        state.session.as_ref().map(|session| session())
    };
    let Some(session) = session else { return };
    clear_moving_env_files(&session.session_id);
    let Some(run) = run_env_event(HookEvent::CwdChanged, session, vec![("old_cwd", json!(old)), ("new_cwd", json!(new))]).await else {
        return;
    };
    {
        let mut state = watcher();
        let mut sorted = run.watch_paths.clone();
        sorted.sort();
        state.asked = run.watch_paths.clone();
        state.asked_sorted = sorted;
    }
    deliver(&run);
    let mut state = watcher();
    if state.initialized {
        restart(&mut state);
    }
}

fn clear_moving_env_files(session: &str) {
    let dir = crate::hooks::session_env_dir(session);
    let Ok(entries) = std::fs::read_dir(&dir) else { return };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if (name.starts_with("filechanged-hook-") || name.starts_with("cwdchanged-hook-")) && crate::hooks::env_file_rank(name).is_some() {
            if let Err(error) = std::fs::write(entry.path(), "") {
                crate::skills::debug_log_line(&format!("Failed to clear cwd env files: {error}"));
            }
        }
    }
}

struct EnvRun {
    results: Vec<crate::hooks::HookResult>,
    watch_paths: Vec<String>,
    system_messages: Vec<String>,
}

async fn run_env_event(event: HookEvent, session: SessionFields, fields: Vec<(&str, Value)>) -> Option<EnvRun> {
    let (runner, cwd) = {
        let state = watcher();
        (state.runner.clone()?, state.cwd.clone())
    };
    let mut payload = serde_json::Map::new();
    payload.insert("session_id".into(), json!(session.session_id));
    payload.insert("transcript_path".into(), json!(session.transcript_path));
    payload.insert("cwd".into(), json!(cwd));
    if let Some(dir) = crate::scratchpad::field_for(&session.session_id) {
        payload.insert("scratchpad_dir".into(), json!(dir));
    }
    if let Some(prompt_id) = session.prompt_id {
        payload.insert("prompt_id".into(), json!(prompt_id));
    }
    if let Some(agent) = crate::main_agent::current() {
        payload.insert("agent_type".into(), json!(agent.agent_type));
    }
    payload.insert("hook_event_name".into(), json!(event.as_str()));
    for (key, value) in fields {
        payload.insert(key.into(), value);
    }
    let run = runner.run_event(event, None, "", &Value::Object(payload)).await;
    runner.stream_progress(&run.records, &session.session_id);
    Some(EnvRun {
        watch_paths: run.results.iter().flat_map(|result| result.watch_paths.clone().unwrap_or_default()).collect(),
        system_messages: run.results.iter().filter_map(|result| result.system_message.clone()).filter(|message| !message.is_empty()).collect(),
        results: run.results,
    })
}

fn deliver(run: &EnvRun) {
    for message in &run.system_messages {
        notify(message.clone(), false);
    }
    for result in &run.results {
        if !result.succeeded && !result.output.is_empty() {
            notify(result.output.clone(), true);
        }
    }
}

async fn on_file_event(path: String, event: &'static str, generation: u64) {
    static SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(8);
    let permit = SLOTS.acquire().await.expect("file hook slots stay open");
    if watcher().generation != generation {
        return;
    }
    crate::skills::debug_log_line(&format!("FileChanged: {event} {path}"));
    let Some(session) = watcher().session.as_ref().map(|session| session()) else { return };
    tokio::spawn(async move {
        let _permit = permit;
        let Some(run) = run_env_event(HookEvent::FileChanged, session, vec![("file_path", json!(path)), ("event", json!(event))]).await else {
            return;
        };
        if !run.watch_paths.is_empty() {
            update_watch_paths(run.watch_paths.clone());
        }
        deliver(&run);
    });
}

fn unique(items: Vec<String>) -> Vec<String> {
    let mut seen = std::collections::HashSet::with_capacity(items.len());
    let keep: Vec<_> = items.iter().map(|item| seen.insert(item.as_str())).collect();
    items.into_iter().zip(keep).filter_map(|(item, first)| first.then_some(item)).collect()
}

fn watch_paths(state: &Watcher) -> Vec<PathBuf> {
    let Some(runner) = &state.runner else { return Vec::new() };
    let mut paths = Vec::new();
    for matcher in runner.watch_config().1 {
        for name in matcher.split('|').map(str::trim).filter(|name| !name.is_empty()) {
            let path = Path::new(name);
            paths.push(if path.is_absolute() { name.to_string() } else { state.base.join(path).to_string_lossy().into_owned() });
        }
    }
    paths.extend(state.asked.iter().cloned());
    unique(paths).into_iter().map(PathBuf::from).collect()
}

fn restart(state: &mut Watcher) {
    state.generation = state.generation.wrapping_add(1);
    let paths = watch_paths(state);
    if !paths.is_empty() {
        start(state, paths);
    }
}

type Stamp = (u64, Option<SystemTime>);

fn scan(paths: &[PathBuf]) -> BTreeMap<PathBuf, Stamp> {
    fn visit(path: &Path, meta: std::fs::Metadata, out: &mut BTreeMap<PathBuf, Stamp>) {
        if meta.is_file() {
            out.insert(path.to_path_buf(), (meta.len(), meta.modified().ok()));
        } else if meta.is_dir() {
            let Ok(entries) = std::fs::read_dir(path) else { return };
            for entry in entries.flatten() {
                let child = entry.path();
                let Ok(kind) = entry.file_type() else { continue };
                if kind.is_symlink() {
                    if let Some(meta) = std::fs::metadata(&child).ok().filter(std::fs::Metadata::is_file) {
                        visit(&child, meta, out);
                    }
                } else if let Ok(meta) = entry.metadata() {
                    visit(&child, meta, out);
                }
            }
        }
    }
    let mut out = BTreeMap::new();
    for path in paths {
        if let Ok(meta) = std::fs::metadata(path) {
            visit(path, meta, &mut out);
        }
    }
    out
}

async fn scan_off_thread(paths: Arc<[PathBuf]>) -> BTreeMap<PathBuf, Stamp> {
    tokio::task::spawn_blocking(move || scan(&paths)).await.expect("file watcher scan")
}

#[test]
fn repeated_watch_paths_keep_first_match_order() {
    let paths: Vec<_> = (0..2048).rev().map(|i| format!("path/{i}")).collect();
    let repeated = paths.iter().chain(paths.iter().rev()).cloned().collect();
    assert_eq!(unique(repeated), paths);
}

fn start(state: &mut Watcher, paths: Vec<PathBuf>) {
    let Ok(handle) = tokio::runtime::Handle::try_current() else { return };
    crate::skills::debug_log_line(&format!("FileChanged: watching {} paths", paths.len()));
    let generation = state.generation;
    handle.spawn(async move {
        let paths: Arc<[PathBuf]> = paths.into();
        let mut seen = scan_off_thread(paths.clone()).await;
        let mut pending: BTreeMap<PathBuf, (&'static str, Instant)> = BTreeMap::new();
        let mut tick = tokio::time::interval(POLL);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tick.tick().await;
            if watcher().generation != generation {
                return;
            }
            let now = Instant::now();
            let current = scan_off_thread(paths.clone()).await;
            if watcher().generation != generation {
                return;
            }
            for path in seen.keys().filter(|path| !current.contains_key(*path)) {
                // A file that came and went before its writes settled was
                // never announced, so its going is not either.
                if !matches!(pending.remove(path), Some(("add", _))) {
                    on_file_event(path.to_string_lossy().into_owned(), "unlink", generation).await;
                }
            }
            for (path, stamp) in &current {
                match seen.get(path) {
                    None => {
                        pending.insert(path.clone(), ("add", now));
                    }
                    Some(before) if before != stamp => {
                        let event = pending.get(path).map_or("change", |(event, _)| *event);
                        pending.insert(path.clone(), (event, now));
                    }
                    Some(_) => {}
                }
            }
            let settled: Vec<(PathBuf, &'static str)> = pending
                .iter()
                .filter(|(_, (_, since))| now.duration_since(*since) >= STABLE)
                .map(|(path, (event, _))| (path.clone(), *event))
                .collect();
            for (path, event) in settled {
                pending.remove(&path);
                on_file_event(path.to_string_lossy().into_owned(), event, generation).await;
            }
            seen = current;
        }
    });
}
