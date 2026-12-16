use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

const ACTIVE_POLL: Duration = Duration::from_millis(400);
const IDLE_POLL: Duration = Duration::from_millis(30_000);
const IDLE_AFTER: Duration = Duration::from_millis(60_000);
const IDLE_CHECK: Duration = Duration::from_millis(10_000);
const DEBOUNCE: Duration = Duration::from_millis(250);
const BURST_GAP: Duration = Duration::from_millis(8_000);
const BURST_CAP: Duration = Duration::from_millis(60_000);
const STORM_LIMIT: u32 = 5;
const STORM_GAP: Duration = Duration::from_millis(2_000);
const STORM_QUIET: Duration = Duration::from_millis(10_000);
const PENDING_CAP: usize = 100;
const REASON_CAP: usize = 500;
const RESYNC: Duration = Duration::from_millis(2_000);
const MODULE_EXTENSIONS: [&str; 9] = [".ts", ".tsx", ".jsx", ".js", ".mjs", ".cjs", ".mts", ".cts", ".wasm"];
const MODS: &str = "Mods";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Repeat {
    Once,
    Again,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Line {
    pub(crate) plugin: String,
    pub(crate) text: String,
    pub(crate) repeat: Repeat,
}

static LINES: Mutex<Vec<Line>> = Mutex::new(Vec::new());

pub(crate) fn tell(plugin: &str, text: &str, repeat: Repeat) {
    let text = crate::mods::dev_mods::clipped(text);
    crate::skills::debug_log_line(&format!("[{plugin}] $.ui.log: {text}"));
    crate::mods::dev_mods::hand_on(plugin, &text, None, || {
        let mut lines = LINES.lock().unwrap_or_else(|error| error.into_inner());
        if lines.len() < PENDING_CAP {
            lines.push(Line { plugin: plugin.to_string(), text: text.clone(), repeat });
            crate::tui::wake();
        }
    });
}

pub(crate) fn take_lines() -> Vec<Line> {
    std::mem::take(&mut *LINES.lock().unwrap_or_else(|error| error.into_inner()))
}

static TURN: AtomicBool = AtomicBool::new(false);
static TURN_EDGE: AtomicBool = AtomicBool::new(false);

pub(crate) fn turn_began() {
    crate::plugin_market::install_join::ahead_of_turn();
    TURN.store(true, Ordering::SeqCst);
    TURN_EDGE.store(true, Ordering::SeqCst);
    ring();
}

pub(crate) fn turn_running() -> bool {
    TURN.load(Ordering::SeqCst)
}

pub(crate) fn turn_ended() {
    TURN.store(false, Ordering::SeqCst);
    TURN_EDGE.store(true, Ordering::SeqCst);
    ring();
}

static MODS_FOLDERS: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

pub(crate) fn watch_mods_folder(folder: &Path) {
    {
        let mut folders = MODS_FOLDERS.lock().unwrap_or_else(|error| error.into_inner());
        if folders.iter().any(|known| known == folder) {
            return;
        }
        folders.push(folder.to_path_buf());
    }
    RESYNC_OWED.store(true, Ordering::SeqCst);
    ring();
}

fn is_mods_folder(folder: &Path) -> bool {
    MODS_FOLDERS.lock().unwrap_or_else(|error| error.into_inner()).iter().any(|known| known == folder)
}

static RESYNC_OWED: AtomicBool = AtomicBool::new(false);

static RING: std::sync::OnceLock<crate::fs_wake::Notifier> = std::sync::OnceLock::new();

fn ring() {
    if let Some(ring) = RING.get() {
        ring.notify();
    }
}

const FOLDER_TICK: Duration = Duration::from_millis(50);

fn watch_on() -> bool {
    crate::env_registry::env_tri("CLAUDE_CODE_PLUGIN_DIR_WATCH") != Some(false)
}

fn watch_plugin_dirs(interactive: bool) -> bool {
    crate::env_registry::env_tri("CLAUDE_CODE_PLUGIN_DIR_WATCH").unwrap_or(interactive)
}

fn watched_roots(interactive: bool) -> Vec<PathBuf> {
    let mut roots = MODS_FOLDERS.lock().unwrap_or_else(|error| error.into_inner()).clone();
    if watch_plugin_dirs(interactive) {
        for root in crate::skills::cli_plugin_roots() {
            if !roots.contains(&root) {
                roots.push(root);
            }
        }
    }
    roots
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Stamp {
    size: u64,
    hash: u64,
}

fn stamp_of(path: &Path) -> Option<Stamp> {
    use std::hash::{Hash, Hasher};
    let bytes = std::fs::read(path).ok()?;
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    bytes.hash(&mut hasher);
    Some(Stamp { size: bytes.len() as u64, hash: hasher.finish() })
}

type Seen = BTreeMap<PathBuf, (Option<SystemTime>, u64)>;

fn seen_of(paths: impl IntoIterator<Item = PathBuf>) -> Seen {
    paths.into_iter().filter_map(|path| {
        let meta = std::fs::metadata(&path).ok().filter(std::fs::Metadata::is_file)?;
        Some((path, (meta.modified().ok(), meta.len())))
    }).collect()
}

fn is_module_source(path: &Path) -> bool {
    let name = path.to_string_lossy();
    MODULE_EXTENSIONS.iter().any(|ext| name.ends_with(ext))
}

fn folder_files(root: &Path) -> Vec<PathBuf> {
    let types = root.join(".claude-plugin").join("types");
    let debug_log = crate::skills::debug_log_path();
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else { continue };
        for entry in entries.flatten() {
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().into_owned();
            if matches!(name.as_str(), "node_modules" | ".git") || name.starts_with('.') && name != ".claude-plugin" || name.ends_with(".log") || path == types {
                continue;
            }
            if debug_log.as_deref() == Some(path.as_path()) {
                continue;
            }
            let Ok(kind) = entry.file_type() else { continue };
            if kind.is_dir() {
                stack.push(path);
            } else if name.ends_with(".json") || is_module_source(&path) {
                out.push(path);
            }
        }
    }
    out
}

fn manifests_of(root: &Path, manifest: Option<&Value>) -> Vec<PathBuf> {
    let mut files = vec![root.join(".claude-plugin").join("plugin.json"), root.join("plugin.json"), root.join("hooks").join("hooks.json")];
    let named = match manifest.and_then(|manifest| manifest.get("hooks")) {
        Some(Value::Array(entries)) => entries.clone(),
        Some(entry) => vec![entry.clone()],
        None => Vec::new(),
    };
    for entry in named {
        if let Some(path) = entry.as_str() {
            let path = crate::config::normalize_lexically(&root.join(path));
            if !files.contains(&path) {
                files.push(path);
            }
        }
    }
    files
}

fn read_manifest(root: &Path) -> Result<Option<Value>, String> {
    match std::fs::read_to_string(root.join(".claude-plugin").join("plugin.json")) {
        Ok(text) => serde_json::from_str::<Value>(&text).map(Some).map_err(|error| format!("Manifest parse error: {error}")),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(format!("the manifest is not readable: {error}")),
    }
}

fn name_of(root: &Path, manifest: Option<&Value>) -> String {
    manifest.and_then(|manifest| manifest.get("name")).and_then(Value::as_str).filter(|name| !name.is_empty()).map(str::to_string)
        .unwrap_or_else(|| root.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default())
}

fn module_of(root: &Path, manifests: &[PathBuf]) -> Option<String> {
    manifests.iter().filter(|path| path.file_name().is_some_and(|name| name != "plugin.json")).find_map(|path| {
        let text = std::fs::read_to_string(path).ok()?;
        let value = serde_json::from_str::<Value>(&text).ok()?;
        value.get("modules")?.as_array()?.first()?.as_str().map(str::to_string)
    }).filter(|module| !module.is_empty() && root.join(module).is_file())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Scope {
    Folder,
    Files,
}

#[derive(Clone, Debug, PartialEq)]
struct Target {
    name: String,
    root: PathBuf,
    scope: Scope,
}

#[derive(Default)]
struct Pacing {
    pending_since: Option<Instant>,
    changed_at: Option<Instant>,
    settled_at: Option<Instant>,
    forced: bool,
}

fn burst_cap(interval: Duration) -> Duration {
    BURST_CAP.max(interval * 3)
}

impl Pacing {
    fn delay(&mut self, now: Instant, interval: Duration) -> Duration {
        let previous = self.changed_at.replace(now);
        let since_first = *self.pending_since.get_or_insert(now);
        let gap = BURST_GAP.max(interval.mul_f64(1.5));
        let settled_long_ago = self.settled_at.is_none_or(|at| now.duration_since(at) >= STORM_GAP);
        let wait = match previous.map(|at| now.duration_since(at)) {
            Some(since) if since >= DEBOUNCE && since < gap && (self.forced || settled_long_ago) => gap,
            _ => DEBOUNCE,
        };
        wait.min((since_first + burst_cap(interval)).saturating_duration_since(now))
    }

    fn fired(&mut self, now: Instant, interval: Duration) {
        self.forced = self.pending_since.is_some_and(|since| now.duration_since(since) >= burst_cap(interval));
        self.pending_since = None;
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BreakerState {
    Open,
    Paused,
    Probing,
    Converged,
}

struct Breaker {
    state: BreakerState,
    count: u32,
    fresh_probe: bool,
    last_admit: Option<Instant>,
    last_change: Option<Instant>,
}

impl Default for Breaker {
    fn default() -> Self {
        Self { state: BreakerState::Open, count: 0, fresh_probe: false, last_admit: None, last_change: None }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Admit {
    Yes,
    No,
    PausedNow,
}

impl Breaker {
    fn saw_change(&mut self, now: Instant) {
        let last = self.last_change.max(self.last_admit);
        self.last_change = Some(now);
        if self.state != BreakerState::Open && last.is_none_or(|at| now.duration_since(at) >= STORM_QUIET) {
            self.state = BreakerState::Open;
            self.count = 0;
        }
    }

    fn admits(&mut self, now: Instant) -> Admit {
        if matches!(self.state, BreakerState::Paused | BreakerState::Converged) {
            return Admit::No;
        }
        let close = self.last_admit.is_some_and(|at| now.duration_since(at) < STORM_GAP);
        self.last_admit = Some(now);
        self.count = if close { self.count + 1 } else { 1 };
        if self.state == BreakerState::Probing && !close && !self.fresh_probe {
            self.state = BreakerState::Open;
        }
        self.fresh_probe = false;
        if self.count <= STORM_LIMIT {
            return Admit::Yes;
        }
        if self.state == BreakerState::Probing {
            self.state = BreakerState::Converged;
            Admit::No
        } else {
            self.state = BreakerState::Paused;
            Admit::PausedNow
        }
    }

    fn deferring(&self) -> bool {
        self.state == BreakerState::Paused
    }

    fn catches_up(&mut self) {
        self.state = BreakerState::Probing;
        self.count = 0;
        self.fresh_probe = true;
    }
}

#[derive(Clone, Copy)]
struct Due {
    at: Instant,
    catch_up: bool,
}

struct Plugin {
    target: Target,
    manifests: Vec<PathBuf>,
    module: Option<String>,
    files: Vec<PathBuf>,
    seen: Seen,
    served: HashMap<PathBuf, Option<Stamp>>,
    pending: BTreeSet<PathBuf>,
    cause: Option<PathBuf>,
    failed: Option<PathBuf>,
    held: bool,
    due: Option<Due>,
    pacing: Pacing,
    breaker: Breaker,
    polled_at: Instant,
    plain: bool,
}

fn first_cause(manifests: &[PathBuf], held: Option<PathBuf>, new: PathBuf) -> PathBuf {
    match held {
        Some(held) if manifests.contains(&held) && !manifests.contains(&new) => held,
        _ => new,
    }
}

fn shown_module(module: Option<&str>) -> String {
    module.map_or_else(|| "none".to_string(), |module| module.trim_start_matches("./").to_string())
}

fn hooks_phrase(events: &[String]) -> String {
    let noun = if events.len() == 1 { "hook" } else { "hooks" };
    let list = if events.is_empty() { String::new() } else { format!(": {}", events.join(", ")) };
    format!("{} {noun}{list}", events.len())
}

fn file_name(path: &Path) -> String {
    path.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default()
}

fn plain_reason(reason: &str) -> String {
    let line: String = reason.lines().next().unwrap_or_default().trim().chars().take(REASON_CAP).collect();
    line.trim_end_matches(['.', '!', '?']).to_string()
}

#[derive(Clone, Debug, PartialEq)]
enum Outcome {
    Reloaded { text: String, refused: Option<String> },
    Unnamed { text: String },
    Restart { text: String },
    Vetoed { text: String, serving: bool },
    Failed { reason: String, serving: bool },
    Paused,
}

impl Outcome {
    fn text(&self) -> String {
        match self {
            Outcome::Reloaded { text, .. } | Outcome::Unnamed { text } | Outcome::Restart { text } | Outcome::Vetoed { text, .. } => text.clone(),
            Outcome::Failed { reason, .. } => format!("reload failed: {reason}"),
            Outcome::Paused => format!("reloading unusually often ({STORM_LIMIT} reloads back to back); pausing, the latest save loads once the directory is quiet, or run /reload-plugins to reload now"),
        }
    }

    fn repeat(&self) -> Repeat {
        match self {
            Outcome::Reloaded { refused: None, .. } => Repeat::Once,
            _ => Repeat::Again,
        }
    }

    fn plain(&self) -> Option<String> {
        Some(match self {
            Outcome::Reloaded { refused: None, .. } => "This mod reloaded after a change to its files.".to_string(),
            Outcome::Reloaded { refused: Some(why), .. } => format!("This mod didn't load: {}.", plain_reason(why)),
            Outcome::Unnamed { .. } => "This mod no longer names any code to run, so nothing of it is running.".to_string(),
            Outcome::Restart { .. } => "This mod changed in a way that needs a restart. It'll load the next time this session starts.".to_string(),
            Outcome::Vetoed { serving: true, .. } => "A change to this mod was blocked by one of your hooks, so the earlier version is still running.".to_string(),
            Outcome::Vetoed { serving: false, .. } => return None,
            Outcome::Failed { reason, serving: true } => format!("This mod's change didn't load, so the earlier version is still running: {}.", plain_reason(reason)),
            Outcome::Failed { reason, serving: false } => format!("Reload failed: {}.", plain_reason(reason)),
            Outcome::Paused => "This mod is changing very often, so reloading is paused. The latest version loads once the changes stop.".to_string(),
        })
    }
}

fn tell_outcome(plugin: &str, plain: bool, outcome: &Outcome) {
    let text = outcome.text();
    match plain.then(|| outcome.plain()).flatten() {
        Some(said) => {
            crate::skills::debug_log_line(&format!("plugin-dir watch: {plugin}: {text}"));
            tell(plugin, &said, outcome.repeat());
        }
        None => tell(plugin, &text, outcome.repeat()),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FolderOutcome {
    Reloaded,
    NotLoaded,
}

fn folder_text(new: bool, outcome: FolderOutcome, root: &Path) -> String {
    let folder = format!("{}{}", file_name(root), std::path::MAIN_SEPARATOR);
    let place = if new { format!("new in {folder}") } else { format!("gone from {folder}") };
    match outcome {
        FolderOutcome::Reloaded => format!("{} ({place})", if new { "loaded" } else { "unloaded" }),
        FolderOutcome::NotLoaded => format!("{place}, not loaded; /plugin shows why"),
    }
}

fn folder_plain(new: bool, outcome: FolderOutcome) -> &'static str {
    match (outcome, new) {
        (FolderOutcome::Reloaded, true) => "This mod is now loaded.",
        (FolderOutcome::Reloaded, false) => "This mod was removed, so it's no longer loaded.",
        (FolderOutcome::NotLoaded, _) => "in this session's mods folder, not loaded; /plugin shows why",
    }
}

fn folder_lines(root: &Path, before: &BTreeMap<String, String>, after: &BTreeMap<String, String>, present: &[String], plain: bool) -> Vec<(String, String)> {
    let word = |new: bool, outcome: FolderOutcome| if plain { folder_plain(new, outcome).to_string() } else { folder_text(new, outcome, root) };
    let mut lines = Vec::new();
    for (child, name) in after {
        if !before.contains_key(child) {
            lines.push((name.clone(), word(true, FolderOutcome::Reloaded)));
        }
    }
    for (child, name) in before {
        if !after.contains_key(child) {
            lines.push((name.clone(), word(false, FolderOutcome::Reloaded)));
        }
    }
    for child in present {
        if !before.contains_key(child) && !after.contains_key(child) {
            lines.push((child.clone(), word(true, FolderOutcome::NotLoaded)));
        }
    }
    lines
}

struct Folder {
    root: PathBuf,
    loaded: BTreeMap<String, String>,
    seen: Seen,
    held: bool,
    due: Option<Due>,
    pacing: Pacing,
    breaker: Breaker,
}

fn folder_marks(root: &Path) -> Seen {
    let mut seen = Seen::new();
    let Ok(entries) = std::fs::read_dir(root) else { return seen };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') || !entry.path().is_dir() {
            continue;
        }
        let dir = entry.path();
        let meta = std::fs::metadata(&dir).ok();
        seen.insert(dir.clone(), (meta.as_ref().and_then(|meta| meta.modified().ok()), 0));
        let marks = dir.join(".claude-plugin");
        if let Ok(meta) = std::fs::metadata(&marks) {
            seen.insert(marks.clone(), (meta.modified().ok(), 0));
        }
        let manifest = marks.join("plugin.json");
        if let Ok(meta) = std::fs::metadata(&manifest) {
            seen.insert(manifest, (meta.modified().ok(), meta.len()));
        }
    }
    seen
}

fn children_of(root: &Path) -> Option<Vec<String>> {
    match crate::plugin_market::inline::classify(root) {
        crate::plugin_market::inline::DirKind::Collection { children, .. } => Some(children),
        crate::plugin_market::inline::DirKind::Unreadable if !root.exists() => Some(Vec::new()),
        _ => None,
    }
}

struct Session {
    runner: Arc<crate::hooks::HookRunner>,
    fields: Arc<dyn Fn() -> crate::hooks::SessionFields + Send + Sync>,
    handle: tokio::runtime::Handle,
    cwd: PathBuf,
    interactive: bool,
}

struct Watch {
    plugins: Vec<Plugin>,
    folders: Vec<Folder>,
    idle: bool,
    idle_checked: Instant,
    synced: Instant,
}

static STARTED: AtomicBool = AtomicBool::new(false);

pub(crate) fn start(
    runner: Arc<crate::hooks::HookRunner>,
    fields: Arc<dyn Fn() -> crate::hooks::SessionFields + Send + Sync>,
    interactive: bool,
) {
    if !watch_on() || STARTED.swap(true, Ordering::SeqCst) {
        return;
    }
    let Ok(handle) = tokio::runtime::Handle::try_current() else { return };
    let cwd = runner.cwd();
    let session = Session { runner, fields, handle, cwd, interactive };
    let spawned = std::thread::Builder::new().name("plugin-dir-watch".into()).spawn(move || run(session));
    if let Err(error) = spawned {
        crate::skills::debug_log_at("ERROR", &format!("plugin-dir watch: did not start: {error}"));
    }
}

fn next_look(watch: &Watch, folders_armed: bool) -> Instant {
    let now = Instant::now();
    if RESYNC_OWED.load(Ordering::SeqCst) || TURN_EDGE.load(Ordering::SeqCst) {
        return now;
    }
    let interval = if watch.idle { IDLE_POLL } else { ACTIVE_POLL };
    let mut at = watch.idle_checked + IDLE_CHECK;
    if !watch.idle {
        at = at.min(watch.synced + RESYNC);
    }
    for plugin in &watch.plugins {
        at = at.min(plugin.polled_at + interval);
        if let Some(due) = plugin.due {
            at = at.min(due.at);
        }
    }
    for folder in &watch.folders {
        if let Some(due) = folder.due {
            at = at.min(due.at);
        }
    }
    if !folders_armed && !watch.folders.is_empty() {
        at = at.min(now + FOLDER_TICK);
    }
    at
}

fn run(session: Session) {
    let now = Instant::now();
    let mut watch = Watch { plugins: Vec::new(), folders: Vec::new(), idle: false, idle_checked: now, synced: now };
    // The thread sleeps until something is due, a turn edge or resync rings,
    // or the file system says a folder of plugins changed.
    let mut waiter = crate::fs_wake::Waiter::new();
    let _ = RING.set(waiter.notifier());
    sync(&session, &mut watch, true);
    // The first look at the folders comes after a tick, once armed: a
    // change since the sync shows in it.
    let mut folders_armed = false;
    loop {
        waiter.wait_until(Some(next_look(&watch, folders_armed)));
        folders_armed = waiter.arm(
            watch.folders.iter().flat_map(|folder| std::iter::once(folder.root.as_path()).chain(folder.seen.keys().map(PathBuf::as_path))),
        );
        let now = Instant::now();
        if RESYNC_OWED.swap(false, Ordering::SeqCst) {
            sync(&session, &mut watch, true);
        } else if now.duration_since(watch.synced) >= RESYNC && !watch.idle {
            sync(&session, &mut watch, false);
        }
        if now.duration_since(watch.idle_checked) >= IDLE_CHECK {
            watch.idle_checked = now;
            let idle = crate::listing_watch::since_interaction() > IDLE_AFTER;
            if idle != watch.idle {
                watch.idle = idle;
                let every = if idle { IDLE_POLL } else { ACTIVE_POLL };
                for plugin in &watch.plugins {
                    crate::skills::debug_log_line(&format!(
                        "plugin-dir watch on {}: {}, polling every {}ms",
                        plugin.target.root.display(),
                        if idle { "idle" } else { "active" },
                        every.as_millis()
                    ));
                }
            }
        }
        let turn_edge = TURN_EDGE.swap(false, Ordering::SeqCst);
        let running = TURN.load(Ordering::SeqCst);
        let interval = if watch.idle { IDLE_POLL } else { ACTIVE_POLL };
        let mut resync = false;
        for index in 0..watch.plugins.len() {
            poll_plugin(&mut watch.plugins[index], now, interval, running);
            let plugin = &mut watch.plugins[index];
            if turn_edge && (plugin.held || plugin.due.is_some()) && !plugin.breaker.deferring() && plugin.cause.is_some() {
                plugin.held = false;
                plugin.due = Some(Due { at: now, catch_up: false });
            }
            if plugin.due.is_some_and(|due| due.at <= now) {
                let due = plugin.due.take().unwrap_or(Due { at: now, catch_up: false });
                if due.catch_up {
                    plugin.breaker.catches_up();
                }
                fire_plugin(&session, plugin, interval);
            }
        }
        for index in 0..watch.folders.len() {
            let folder = &mut watch.folders[index];
            poll_folder(folder, now, running);
            if turn_edge && (folder.held || folder.due.is_some()) && !folder.breaker.deferring() {
                folder.held = false;
                folder.due = Some(Due { at: now, catch_up: false });
            }
            if folder.due.is_some_and(|due| due.at <= now) {
                let due = folder.due.take().unwrap_or(Due { at: now, catch_up: false });
                if due.catch_up {
                    folder.breaker.catches_up();
                }
                resync |= fire_folder(&session, folder);
            }
        }
        if resync {
            sync(&session, &mut watch, true);
        }
    }
}

fn targets(session: &Session, roots: &[PathBuf], with_inline: bool, known: &[Plugin]) -> Vec<Target> {
    let mut targets = Vec::new();
    let mut push = |target: Target| {
        if !targets.iter().any(|known: &Target| known.root == target.root) {
            targets.push(target);
        }
    };
    let under_root = |path: &Path| roots.iter().any(|root| root == path || path.parent() == Some(root.as_path()));
    if with_inline {
        for (name, root, _) in crate::skills::inline_entries().filter_map(Result::ok) {
            if under_root(&root) {
                push(Target { name, root, scope: Scope::Folder });
            }
        }
        for folder in MODS_FOLDERS.lock().unwrap_or_else(|error| error.into_inner()).clone() {
            for child in children_of(&folder).unwrap_or_default() {
                let root = folder.join(&child);
                if roots.contains(&folder) {
                    let manifest = read_manifest(&root).ok().flatten();
                    push(Target { name: name_of(&root, manifest.as_ref()), root, scope: Scope::Folder });
                }
            }
        }
    } else {
        for plugin in known.iter().filter(|plugin| plugin.target.scope == Scope::Folder) {
            push(plugin.target.clone());
        }
    }
    for plugin in crate::skills::skills_dir_lane(&session.cwd).plugins.into_iter().filter(|plugin| plugin.enabled) {
        push(Target { name: plugin.name, root: plugin.root, scope: Scope::Files });
    }
    targets
}

fn sync(session: &Session, watch: &mut Watch, full: bool) {
    watch.synced = Instant::now();
    let roots = watched_roots(session.interactive);
    let mut wanted: Vec<(Target, Vec<PathBuf>, Option<String>)> = Vec::new();
    for target in targets(session, &roots, full, &watch.plugins) {
        let manifest = read_manifest(&target.root).ok().flatten();
        let manifests = manifests_of(&target.root, manifest.as_ref());
        let Some(module) = module_of(&target.root, &manifests) else { continue };
        wanted.push((target, manifests, Some(module)));
    }
    let changed = wanted.len() != watch.plugins.len() || wanted.iter().zip(&watch.plugins).any(|((target, _, _), known)| *target != known.target);
    if changed {
        let mut kept: Vec<Plugin> = Vec::new();
        for (target, manifests, module) in wanted {
            if let Some(index) = watch.plugins.iter().position(|known| known.target == target) {
                kept.push(watch.plugins.swap_remove(index));
                continue;
            }
            kept.push(new_plugin(target, manifests, module));
        }
        watch.plugins = kept;
    }
    if full {
        let mut folders = Vec::new();
        for root in &roots {
            if !matches!(crate::plugin_market::inline::classify(root), crate::plugin_market::inline::DirKind::Collection { .. } | crate::plugin_market::inline::DirKind::Unreadable) {
                continue;
            }
            let loaded = loaded_children(root);
            match watch.folders.iter().position(|known| known.root == *root) {
                Some(index) => {
                    let mut folder = watch.folders.swap_remove(index);
                    folder.loaded = loaded;
                    folders.push(folder);
                }
                None => folders.push(Folder {
                    root: root.clone(),
                    loaded,
                    seen: folder_marks(root),
                    held: false,
                    due: None,
                    pacing: Pacing::default(),
                    breaker: Breaker::default(),
                }),
            }
        }
        watch.folders = folders;
    }
    if changed || full {
        let names: Vec<&str> = watch.plugins.iter().map(|plugin| plugin.target.name.as_str()).collect();
        let roots: Vec<String> = watch.folders.iter().map(|folder| folder.root.display().to_string()).collect();
        crate::skills::debug_log_line(&format!(
            "plugin-dir watch: watching {}; folders of plugins {}",
            if names.is_empty() { "nothing".to_string() } else { names.join(", ") },
            if roots.is_empty() { "none".to_string() } else { roots.join(", ") }
        ));
    }
}

fn loaded_children(root: &Path) -> BTreeMap<String, String> {
    let mut loaded = BTreeMap::new();
    if is_mods_folder(root) {
        for child in children_of(root).unwrap_or_default() {
            let plugin = root.join(&child);
            let manifest = read_manifest(&plugin).ok().flatten();
            let name = name_of(&plugin, manifest.as_ref());
            if crate::mods::patterns_of(&name).is_some() {
                loaded.insert(child, name);
            }
        }
        return loaded;
    }
    for (name, plugin, _) in crate::skills::inline_entries().filter_map(Result::ok) {
        if plugin.parent() == Some(root) {
            loaded.insert(file_name(&plugin), name);
        }
    }
    loaded
}

fn module_files(name: &str, root: &Path, module: Option<&str>) -> Vec<PathBuf> {
    let Some(module) = module else { return Vec::new() };
    match crate::hooks_module_scan::scan(name, root, module) {
        Ok(scanned) => scanned.files,
        Err(_) => vec![crate::config::normalize_lexically(&root.join(module))],
    }
}

fn watched_files(plugin: &Plugin) -> Vec<PathBuf> {
    match plugin.target.scope {
        Scope::Folder => folder_files(&plugin.target.root),
        Scope::Files => {
            let mut files: Vec<PathBuf> = plugin.manifests.iter().chain(&plugin.files).cloned().collect();
            files.sort();
            files.dedup();
            files
        }
    }
}

fn new_plugin(target: Target, manifests: Vec<PathBuf>, module: Option<String>) -> Plugin {
    let files = module_files(&target.name, &target.root, module.as_deref());
    let plain = target.root.parent().is_some_and(is_mods_folder);
    let mut plugin = Plugin {
        target,
        manifests,
        module,
        files,
        seen: Seen::new(),
        served: HashMap::new(),
        pending: BTreeSet::new(),
        cause: None,
        failed: None,
        held: false,
        due: None,
        pacing: Pacing::default(),
        breaker: Breaker::default(),
        polled_at: Instant::now(),
        plain,
    };
    plugin.seen = seen_of(watched_files(&plugin));
    serve(&mut plugin);
    plugin
}

fn serve(plugin: &mut Plugin) {
    plugin.served = plugin.manifests.iter().chain(&plugin.files).map(|path| (path.clone(), stamp_of(path))).collect();
}

fn poll_plugin(plugin: &mut Plugin, now: Instant, interval: Duration, running: bool) {
    if now.duration_since(plugin.polled_at) < interval {
        return;
    }
    plugin.polled_at = now;
    let seen = seen_of(watched_files(plugin));
    if seen == plugin.seen {
        return;
    }
    let changed: Vec<PathBuf> = seen.keys().chain(plugin.seen.keys())
        .filter(|path| seen.get(*path) != plugin.seen.get(*path))
        .cloned()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    plugin.seen = seen;
    let mut fresh = false;
    for path in changed {
        let matters = plugin.manifests.contains(&path) || plugin.files.contains(&path) || plugin.failed.is_some() && is_module_source(&path);
        if !matters {
            continue;
        }
        if plugin.served.get(&path).is_some_and(|served| *served == stamp_of(&path)) && plugin.failed.is_none() {
            plugin.pending.remove(&path);
            if plugin.pending.is_empty() {
                plugin.cause = None;
                plugin.due = None;
                plugin.held = false;
                plugin.pacing.pending_since = None;
            }
            continue;
        }
        plugin.cause = Some(first_cause(&plugin.manifests, plugin.cause.take(), path.clone()));
        plugin.pending.insert(path);
        fresh = true;
    }
    if !fresh {
        return;
    }
    plugin.breaker.saw_change(now);
    let delay = plugin.pacing.delay(now, interval);
    if plugin.breaker.deferring() {
        if plugin.due.is_none() {
            plugin.due = Some(Due { at: now + STORM_QUIET, catch_up: true });
        }
        return;
    }
    if running {
        plugin.due = None;
        plugin.held = true;
        return;
    }
    plugin.due = Some(Due { at: now + delay, catch_up: false });
}

fn fire_plugin(session: &Session, plugin: &mut Plugin, interval: Duration) {
    let Some(cause) = plugin.cause.clone() else { return };
    plugin.held = false;
    let now = Instant::now();
    match plugin.breaker.admits(now) {
        Admit::Yes => {}
        Admit::No => {
            if plugin.breaker.deferring() {
                plugin.due = Some(Due { at: now + STORM_QUIET, catch_up: true });
            }
            return;
        }
        Admit::PausedNow => {
            tell_outcome(&plugin.target.name, plugin.plain, &Outcome::Paused);
            plugin.due = Some(Due { at: now + STORM_QUIET, catch_up: true });
            return;
        }
    }
    let cause = plugin.failed.clone().map_or(cause.clone(), |failed| first_cause(&plugin.manifests, Some(failed), cause));
    plugin.pacing.fired(now, interval);
    plugin.pending.clear();
    plugin.cause = None;
    let serving = crate::mods::patterns_of(&plugin.target.name).is_some();
    let outcome = if plugin.target.scope == Scope::Files && config_change_blocked(session, &cause) {
        Outcome::Vetoed { text: format!("{} changed; a ConfigChange hook blocked the reload, the loaded version stays", file_name(&cause)), serving }
    } else {
        reload_plugin(session, plugin, &cause, serving)
    };
    match &outcome {
        Outcome::Failed { .. } => plugin.failed = Some(cause),
        Outcome::Vetoed { .. } => {}
        _ => plugin.failed = None,
    }
    tell_outcome(&plugin.target.name, plugin.plain, &outcome);
    plugin.pacing.settled_at = Some(Instant::now());
    plugin.seen = seen_of(watched_files(plugin));
}

fn config_change_blocked(session: &Session, path: &Path) -> bool {
    let fields = (session.fields)();
    session.handle.block_on(session.runner.config_change_blocked("skills", path, fields))
}

fn reload_module(session: &Session, plugin: &Plugin) -> Result<Vec<String>, String> {
    crate::mods::undeclare(&plugin.target.root);
    if crate::plugin_hooks::load(&plugin.target.root).is_err() {
        return Err(format!("{}: plugin hooks could not be loaded", plugin.target.name));
    }
    let made = session.handle.block_on(crate::mods::reload());
    for made in made {
        if let crate::mods::Reloaded::Failed { plugin: name, why } = made {
            if name == plugin.target.name {
                return Err(why);
            }
        }
    }
    Ok(crate::mods::patterns_of(&plugin.target.name).unwrap_or_default())
}

fn reload_plugin(session: &Session, plugin: &mut Plugin, cause: &Path, serving: bool) -> Outcome {
    let failed = |reason: String| Outcome::Failed { reason, serving };
    if !plugin.manifests.contains(&cause.to_path_buf()) {
        let outcome = match reload_module(session, plugin) {
            Ok(events) => Outcome::Reloaded { text: format!("reloaded ({})", hooks_phrase(&events)), refused: None },
            Err(reason) => failed(reason),
        };
        plugin.files = module_files(&plugin.target.name, &plugin.target.root, plugin.module.as_deref());
        serve(plugin);
        return outcome;
    }
    let manifest = match read_manifest(&plugin.target.root) {
        Ok(manifest) => manifest,
        Err(error) => return failed(format!("{}: {error}", plugin.target.name)),
    };
    if name_of(&plugin.target.root, manifest.as_ref()) != plugin.target.name {
        return Outcome::Restart { text: format!("{} changed; restart to apply", file_name(cause)) };
    }
    let before = plugin.module.clone();
    plugin.manifests = manifests_of(&plugin.target.root, manifest.as_ref());
    plugin.module = module_of(&plugin.target.root, &plugin.manifests);
    // The plugin's command hooks are read again with the settings.
    // The settings reload spawns onto the session's runtime.
    {
        let _runtime = session.handle.enter();
        crate::config::reload_settings();
        crate::listing_watch::invalidate();
    }
    let head = format!("{} changed \u{2014} ", file_name(cause));
    let outcome = match &plugin.module {
        None => {
            crate::mods::undeclare(&plugin.target.root);
            session.handle.block_on(crate::mods::reload());
            let unloaded = match &before {
                None => "nothing to unload".to_string(),
                Some(module) => format!("{} unloaded", shown_module(Some(module))),
            };
            Outcome::Unnamed { text: format!("{head}names no hooks module now; {unloaded}") }
        }
        Some(now) => match reload_module(session, plugin) {
            Ok(events) => {
                let (was, is) = (shown_module(before.as_deref()), shown_module(Some(now)));
                let modules = if was == is { format!("{is} unchanged") } else { format!("{was} \u{2192} {is}") };
                Outcome::Reloaded { text: format!("{head}reloaded (modules: {modules}; {})", hooks_phrase(&events)), refused: None }
            }
            Err(reason) => failed(reason),
        },
    };
    plugin.files = module_files(&plugin.target.name, &plugin.target.root, plugin.module.as_deref());
    serve(plugin);
    outcome
}

fn poll_folder(folder: &mut Folder, now: Instant, running: bool) {
    let seen = folder_marks(&folder.root);
    if seen == folder.seen {
        return;
    }
    folder.seen = seen;
    folder.breaker.saw_change(now);
    let delay = folder.pacing.delay(now, Duration::ZERO);
    if folder.breaker.deferring() {
        if folder.due.is_none() {
            folder.due = Some(Due { at: now + STORM_QUIET, catch_up: true });
        }
        return;
    }
    if running {
        folder.due = None;
        folder.held = true;
        return;
    }
    folder.due = Some(Due { at: now + delay, catch_up: false });
}

fn fire_folder(session: &Session, folder: &mut Folder) -> bool {
    folder.held = false;
    let now = Instant::now();
    folder.pacing.fired(now, Duration::ZERO);
    let Some(present) = children_of(&folder.root) else { return false };
    let gone = folder.loaded.keys().any(|child| !present.contains(child));
    let added = present.iter().any(|child| !folder.loaded.contains_key(child));
    if !gone && !added {
        folder.pacing.settled_at = Some(Instant::now());
        return false;
    }
    match folder.breaker.admits(now) {
        Admit::Yes => {}
        Admit::No => {
            if folder.breaker.deferring() {
                folder.due = Some(Due { at: now + STORM_QUIET, catch_up: true });
            }
            return false;
        }
        Admit::PausedNow => {
            let plain = is_mods_folder(&folder.root);
            if !plain {
                tell(&file_name(&folder.root), &Outcome::Paused.text(), Repeat::Again);
            }
            folder.due = Some(Due { at: now + STORM_QUIET, catch_up: true });
            return false;
        }
    }
    let plain = is_mods_folder(&folder.root);
    reload_folder(session, folder, &present);
    let after = loaded_children(&folder.root);
    for (plugin, text) in folder_lines(&folder.root, &folder.loaded, &after, &present, plain) {
        tell(&plugin, &text, Repeat::Again);
    }
    folder.loaded = after;
    folder.pacing.settled_at = Some(Instant::now());
    true
}

fn reload_folder(session: &Session, folder: &Folder, present: &[String]) {
    let gone: Vec<PathBuf> = folder.loaded.keys().filter(|child| !present.contains(child)).map(|child| folder.root.join(child)).collect();
    for root in &gone {
        crate::mods::undeclare(root);
    }
    if is_mods_folder(&folder.root) {
        for child in present {
            let root = folder.root.join(child);
            crate::mods::undeclare(&root);
            let _ = crate::plugin_hooks::load(&root);
        }
    } else {
        crate::skills::reexpand_cli_plugin_dirs();
        // Each plugin folder is read again, which declares its module.
        for entry in crate::skills::inline_entries() {
            drop(entry);
        }
        crate::localcmd::refresh_plugins(&session.cwd);
        let _runtime = session.handle.enter();
        crate::config::reload_settings();
        crate::listing_watch::invalidate();
    }
    session.handle.block_on(crate::mods::reload());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_burst_waits_for_the_gap_and_never_past_the_cap() {
        let start = Instant::now();
        let mut pacing = Pacing::default();
        assert_eq!(pacing.delay(start, Duration::ZERO), DEBOUNCE);
        assert_eq!(pacing.delay(start + Duration::from_secs(1), Duration::ZERO), BURST_GAP);
        assert_eq!(pacing.delay(start + Duration::from_millis(1100), Duration::ZERO), DEBOUNCE);
        assert_eq!(pacing.delay(start + Duration::from_millis(54_500), Duration::ZERO), DEBOUNCE);
        assert_eq!(pacing.delay(start + Duration::from_secs(55), Duration::ZERO), Duration::from_secs(5));
        pacing.fired(start + Duration::from_secs(60), Duration::ZERO);
        assert!(pacing.forced && pacing.pending_since.is_none());
        let mut idle = Pacing::default();
        idle.delay(start, IDLE_POLL);
        assert_eq!(idle.delay(start + Duration::from_secs(1), IDLE_POLL), Duration::from_secs(45));
    }

    #[test]
    fn a_reload_settled_just_now_keeps_the_debounce() {
        let start = Instant::now();
        let mut pacing = Pacing { settled_at: Some(start), ..Pacing::default() };
        pacing.delay(start, Duration::ZERO);
        assert_eq!(pacing.delay(start + Duration::from_secs(1), Duration::ZERO), DEBOUNCE);
    }

    #[test]
    fn the_sixth_reload_back_to_back_pauses_until_the_folder_is_quiet() {
        let start = Instant::now();
        let mut breaker = Breaker::default();
        for step in 0..5 {
            let at = start + Duration::from_millis(step * 500);
            breaker.saw_change(at);
            assert_eq!(breaker.admits(at), Admit::Yes);
        }
        let sixth = start + Duration::from_millis(2500);
        breaker.saw_change(sixth);
        assert_eq!(breaker.admits(sixth), Admit::PausedNow);
        assert!(breaker.deferring());
        assert_eq!(breaker.admits(sixth), Admit::No);
        breaker.catches_up();
        assert_eq!(breaker.admits(sixth + STORM_QUIET), Admit::Yes);
        let mut paused = Breaker { state: BreakerState::Paused, last_change: Some(start), ..Breaker::default() };
        paused.saw_change(start + STORM_QUIET);
        assert_eq!(paused.state, BreakerState::Open);
        assert_eq!(
            Outcome::Paused.text(),
            "reloading unusually often (5 reloads back to back); pausing, the latest save loads once the directory is quiet, or run /reload-plugins to reload now"
        );
    }

    #[test]
    fn folder_lines_name_what_came_and_went_in_the_watchs_words_or_plain_ones() {
        let root = Path::new("/w/plugins");
        let before: BTreeMap<String, String> = [("old".to_string(), "old-plugin".to_string()), ("kept".to_string(), "kept".to_string())].into();
        let after: BTreeMap<String, String> = [("kept".to_string(), "kept".to_string()), ("new".to_string(), "new-plugin".to_string())].into();
        let present = vec!["kept".to_string(), "new".to_string(), "broken".to_string()];
        let sep = std::path::MAIN_SEPARATOR;
        assert_eq!(folder_lines(root, &before, &after, &present, false), vec![
            ("new-plugin".to_string(), format!("loaded (new in plugins{sep})")),
            ("old-plugin".to_string(), format!("unloaded (gone from plugins{sep})")),
            ("broken".to_string(), format!("new in plugins{sep}, not loaded; /plugin shows why")),
        ]);
        assert_eq!(folder_lines(root, &before, &after, &present, true), vec![
            ("new-plugin".to_string(), "This mod is now loaded.".to_string()),
            ("old-plugin".to_string(), "This mod was removed, so it's no longer loaded.".to_string()),
            ("broken".to_string(), "in this session's mods folder, not loaded; /plugin shows why".to_string()),
        ]);
    }

    #[test]
    fn plugin_outcomes_read_as_the_reference_words_them() {
        assert_eq!(hooks_phrase(&["tool.call".into(), "session.start".into()]), "2 hooks: tool.call, session.start");
        assert_eq!(hooks_phrase(&[]), "0 hooks");
        let reloaded = Outcome::Reloaded { text: "reloaded (1 hook: tool.call)".into(), refused: None };
        assert_eq!(reloaded.repeat(), Repeat::Once);
        assert_eq!(reloaded.plain().as_deref(), Some("This mod reloaded after a change to its files."));
        let failed = Outcome::Failed { reason: "mod.ts: Unexpected token.\nat line 3".into(), serving: true };
        assert_eq!(failed.text(), "reload failed: mod.ts: Unexpected token.\nat line 3");
        assert_eq!(failed.plain().as_deref(), Some("This mod's change didn't load, so the earlier version is still running: mod.ts: Unexpected token."));
        assert_eq!(Outcome::Failed { reason: "boom!".into(), serving: false }.plain().as_deref(), Some("Reload failed: boom."));
        assert_eq!(Outcome::Vetoed { text: String::new(), serving: false }.plain(), None);
        let manifests = vec![PathBuf::from("/p/.claude-plugin/plugin.json")];
        assert_eq!(first_cause(&manifests, Some(manifests[0].clone()), PathBuf::from("/p/mod.ts")), manifests[0]);
        assert_eq!(first_cause(&manifests, Some(PathBuf::from("/p/a.ts")), PathBuf::from("/p/mod.ts")), PathBuf::from("/p/mod.ts"));
    }

    #[test]
    fn a_plugins_hooks_files_name_its_module_and_its_folder_files_skip_noise() {
        let dir = std::env::temp_dir().join(format!("plugin-watch-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(dir.join(".claude-plugin")).unwrap();
        std::fs::create_dir_all(dir.join("hooks")).unwrap();
        std::fs::create_dir_all(dir.join("node_modules")).unwrap();
        std::fs::write(dir.join(".claude-plugin").join("plugin.json"), r#"{"name":"m","hooks":"./extra.json"}"#).unwrap();
        std::fs::write(dir.join("hooks").join("hooks.json"), r#"{"modules":["./mod.ts"]}"#).unwrap();
        std::fs::write(dir.join("mod.ts"), "export default {}").unwrap();
        std::fs::write(dir.join("README.md"), "x").unwrap();
        std::fs::write(dir.join("debug.log"), "x").unwrap();
        std::fs::write(dir.join("node_modules").join("x.js"), "x").unwrap();
        let manifest = read_manifest(&dir).unwrap();
        let manifests = manifests_of(&dir, manifest.as_ref());
        assert!(manifests.contains(&dir.join("extra.json")));
        assert_eq!(module_of(&dir, &manifests).as_deref(), Some("./mod.ts"));
        assert_eq!(name_of(&dir, manifest.as_ref()), "m");
        let mut files = folder_files(&dir);
        files.sort();
        assert_eq!(files, vec![dir.join(".claude-plugin").join("plugin.json"), dir.join("hooks").join("hooks.json"), dir.join("mod.ts")]);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
