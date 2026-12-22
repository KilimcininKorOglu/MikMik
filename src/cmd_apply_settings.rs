use std::io::{IsTerminal, Read, Write};
use crate::platform::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::Path;
use std::time::{Duration, SystemTime};

use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use crate::config;
use crate::hooks::{HookEvent, HookRunner};
use crate::console;
use crate::node_path::{basename, dirname, error_code, join, node_error, resolve};
use crate::tui::apply_settings::{js_ordered, normalize_text, tildify, Entry, Outcome, Screen};

const COMMAND: &str = "mikmik apply-project-settings";
const NOTHING_WAITING: &str = "Nothing is waiting. Cloud sessions already use your settings and this folder's on this computer.";
const OWN_SETTINGS: [&str; 2] = ["settings.json", "cowork_settings.json"];
const SETTINGS_LIMIT: u64 = 2 * 1024 * 1024;
const RECORD_LIMIT: u64 = 8 * SETTINGS_LIMIT;
const STAGING_AGE: Duration = Duration::from_secs(15 * 60);
const STAGING: &str = ".accepting-";

#[derive(Clone, Copy, PartialEq)]
enum Slot {
    Own,
    OwnCowork,
    Project,
    Local,
    Legacy,
}

impl Slot {
    fn own(self) -> bool {
        matches!(self, Slot::Own | Slot::OwnCowork)
    }

    fn source(self) -> &'static str {
        match self {
            Slot::Own | Slot::OwnCowork => "user_settings",
            Slot::Project => "project_settings",
            Slot::Local | Slot::Legacy => "local_settings",
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Note {
    Changed,
    NewHere,
    Moved,
    RecordUnreadable,
}

#[derive(Clone)]
struct Waiting {
    slot: Slot,
    path: String,
    accepted: Option<String>,
    live: Option<String>,
    note: Note,
}

pub fn run(_rest: &[String]) -> i32 {
    let slots = Slots::here();
    if let Some(refusal) = refusal(&slots) {
        console::cli_failure(&refusal);
        return 1;
    }
    let store = Store { dir: join(&crate::platform::home_dir().unwrap_or_default().to_string_lossy(), ".claude/state/served-calls") };
    let config_home = resolve(&config_home());
    let own: Vec<(Slot, String)> = vec![(Slot::Own, join(&config_home, OWN_SETTINGS[0])), (Slot::OwnCowork, join(&config_home, OWN_SETTINGS[1]))];
    let gate = Gate::load(&config_home, &slots.cwd);
    let mut screen: Option<Screen> = None;
    let mut lines = Vec::new();
    let mut total = 0;
    for round in 0.. {
        let project = scan_project(&store, &slots);
        let mut unreadable = Vec::new();
        let mut files = Vec::new();
        for (slot, path) in &own {
            match scan_own(&store, *slot, path) {
                Scan::Nothing => {}
                Scan::Unreadable => unreadable.push(path.clone()),
                Scan::Waiting(waiting) => files.push(waiting),
            }
        }
        files.extend(project.files.iter().cloned());
        if round == 0 {
            for path in unreadable.iter().chain(&project.unreadable) {
                lines.push(format!("{} could not be read, so it cannot be shown or accepted. Cloud sessions keep using what you accepted before.", shown_path(path)));
            }
            for path in &project.linked {
                lines.push(format!("{} cannot be taken as this folder's own file: it is a link to another file, has a second name (a hard link), sits in a .claude folder that is a link, or could not be examined. So it cannot be accepted here, and cloud sessions keep using what you accepted before. A plain file with no other name, in a plain .claude folder you can read, changes that.", shown_path(path)));
            }
        }
        if files.is_empty() {
            if total == 0 && unreadable.is_empty() && project.unreadable.is_empty() && project.linked.is_empty() {
                lines.push(NOTHING_WAITING.to_string());
            }
            break;
        }
        let entries: Vec<Entry> = files
            .iter()
            .map(|file| Entry { path: file.path.clone(), current: file.accepted.clone(), proposed: file.live.clone().unwrap_or_default(), note: note(file) })
            .collect();
        let own_files = files.iter().any(|file| file.slot.own());
        let mut accepted = 0;
        let ended = screen.get_or_insert_with(Screen::open).review(&entries, own_files, &mut |index| match accept(&store, &slots, &gate, &files[index]) {
            Ok(Outcome::Applied) => {
                accepted += 1;
                Ok(Outcome::Applied)
            }
            Ok(outcome) => Ok(outcome),
            Err(fault) if matches!(fault.code.as_str(), "EACCES" | "EPERM" | "EROFS" | "EBUSY") => Ok(Outcome::NotWritable),
            Err(fault) => Err(fault.message),
        });
        lines.extend(ended);
        if accepted == 0 {
            break;
        }
        total += accepted;
    }
    if let Some(screen) = screen {
        screen.close();
    }
    println!("{}", lines.join("\n"));
    0
}

fn shown_path(path: &str) -> String {
    crate::cmd_purge::sanitize(&tildify(path))
}

fn note(file: &Waiting) -> &'static str {
    if file.slot.own() && file.note == Note::Changed {
        return if file.live.is_none() {
            "Your own settings file is gone; cloud sessions keep using what you accepted"
        } else {
            "Your own settings, the part kept for cloud sessions: not what you accepted, which cloud sessions keep using"
        };
    }
    match file.note {
        Note::NewHere => "Cloud sessions have used this folder before, and never with a file at this path, so nothing in it counts until you accept it",
        Note::Moved => "This folder's settings file used to be somewhere else; what you accepted there still counts until you accept this one",
        Note::RecordUnreadable => "This computer's record of what you accepted could not be read, so the whole file is shown as new and none of it counts until you accept it",
        Note::Changed if file.live.is_none() => "The file is gone; cloud sessions keep using the version you accepted",
        Note::Changed if file.accepted.is_none() => "There was no file here when you last accepted, so nothing in it counts until you accept it",
        Note::Changed => "Different from the version you accepted; cloud sessions keep using that one",
    }
}

fn refusal(slots: &Slots) -> Option<String> {
    if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
        return Some(format!(
            "{COMMAND} shows you changes and waits for your answer, so it needs a terminal. Run it yourself in a terminal in the project folder."
        ));
    }
    if crate::argv::args().nth(1).as_deref() != Some("apply-project-settings") {
        return Some(format!(
            "Run it as \"{COMMAND}\", with nothing between \"mikmik\" and \"apply-project-settings\": it has to start with this folder's own settings files switched off."
        ));
    }
    if config_home_in_folder(slots) {
        return Some("Run it with CLAUDE_CONFIG_DIR set outside this folder: it points into the folder, so the settings this process itself reads are this folder's own files, and it has to start with those switched off.".into());
    }
    None
}

fn config_home() -> String {
    crate::unicode_norm::nfc(&config::config_dir().to_string_lossy())
}

fn spellings(path: &str) -> Vec<String> {
    let resolved = resolve(path);
    let mut forms = vec![resolved.clone()];
    if let Ok(real) = crate::platform::canonicalize(&resolved) {
        let real = real.to_string_lossy().into_owned();
        if real != resolved {
            forms.push(real);
        }
    }
    forms
}

fn within(path: &str, folder: &str) -> bool {
    path == folder || path.starts_with(&format!("{}/", folder.trim_end_matches('/')))
}

fn missing(error: &std::io::Error) -> bool {
    crate::platform::errno(&error) == Some(libc::ENOENT)
}

enum Follow {
    Absent,
    Unfollowable,
    Path(String),
}

fn follow(path: &str) -> Follow {
    match crate::platform::canonicalize(path) {
        Ok(real) => Follow::Path(real.to_string_lossy().into_owned()),
        Err(error) if !missing(&error) => Follow::Unfollowable,
        Err(_) => match std::fs::symlink_metadata(path) {
            Err(error) if missing(&error) => Follow::Absent,
            _ => Follow::Unfollowable,
        },
    }
}

fn config_home_in_folder(slots: &Slots) -> bool {
    let home = config_home();
    let mut folders = vec![slots.cwd.clone()];
    folders.extend([&slots.project, &slots.local, &slots.legacy].into_iter().flatten().map(|path| dirname(&dirname(path))));
    let forms: Vec<String> = folders.iter().flat_map(|folder| spellings(folder)).collect();
    let inside = |path: &str| forms.iter().any(|folder| within(path, folder));
    let user_home = crate::platform::home_dir().map(|dir| dir.to_string_lossy().into_owned()).unwrap_or_default();
    if resolve(&home) != join(&resolve(&user_home), ".claude") && spellings(&home).iter().any(|form| inside(form)) {
        return true;
    }
    let real = match follow(&home) {
        Follow::Absent => return false,
        Follow::Unfollowable => return true,
        Follow::Path(real) => real,
    };
    let default_real = match follow(&user_home) {
        Follow::Path(path) => Some(join(&path, ".claude")),
        _ => None,
    };
    if default_real.as_deref() != Some(real.as_str()) && inside(&real) {
        return true;
    }
    for name in OWN_SETTINGS {
        let path = join(&home, name);
        match crate::platform::lstat(&path) {
            Ok(metadata) if metadata.is_file() && metadata.nlink() > 1 => return true,
            Ok(_) => {}
            Err(error) if missing(&error) => continue,
            Err(_) => return true,
        }
        match follow(&path) {
            Follow::Absent => continue,
            Follow::Unfollowable => return true,
            Follow::Path(target) => {
                if target != join(&real, name) && inside(&target) {
                    return true;
                }
            }
        }
    }
    false
}

struct Slots {
    cwd: String,
    key: String,
    project: Option<String>,
    local: Option<String>,
    legacy: Option<String>,
    linked_away: Vec<Slot>,
}

impl Slots {
    fn here() -> Slots {
        let cwd = crate::unicode_norm::nfc(&std::env::current_dir().map(|dir| dir.to_string_lossy().into_owned()).unwrap_or_default());
        let here = resolve(&cwd);
        let project = Some(join(&here, ".claude/settings.json")).filter(|path| !is_user_settings(path));
        let root = config::local_settings_root(Path::new(&cwd)).to_string_lossy().into_owned();
        let local = Some(join(&root, ".claude/settings.local.json"));
        let legacy = (root != here).then(|| join(&here, ".claude/settings.local.json"));
        let mut slots = Slots { key: format!("{cwd}\0"), cwd, project, local, legacy, linked_away: Vec::new() };
        slots.linked_away = slots.paths().into_iter().filter(|(_, path)| linked_away(path)).map(|(slot, _)| slot).collect();
        slots
    }

    fn paths(&self) -> Vec<(Slot, String)> {
        [(Slot::Project, &self.project), (Slot::Local, &self.local), (Slot::Legacy, &self.legacy)]
            .into_iter()
            .filter_map(|(slot, path)| path.clone().map(|path| (slot, path)))
            .collect()
    }

    fn folder(&self) -> FolderRecord {
        FolderRecord { project: self.project.clone(), local: self.local.clone(), legacy: self.legacy.clone() }
    }
}

fn real(path: &str) -> String {
    match crate::platform::canonicalize(path) {
        Ok(real) => real.to_string_lossy().into_owned(),
        Err(_) if dirname(path) != path => join(&real(&dirname(path)), &basename(path)),
        Err(_) => path.to_string(),
    }
}

fn is_user_settings(path: &str) -> bool {
    let home = config_home();
    let ours = [resolve(path), real(path)];
    OWN_SETTINGS.iter().map(|name| join(&home, name)).any(|own| {
        [resolve(&own), real(&own)].iter().any(|theirs| ours.iter().any(|mine| mine == theirs || cfg!(target_os = "macos") && mine.to_lowercase() == theirs.to_lowercase()))
    })
}

fn linked_away(path: &str) -> bool {
    let Ok(target) = crate::platform::canonicalize(path) else {
        for candidate in [dirname(path), path.to_string()] {
            match std::fs::symlink_metadata(&candidate) {
                Ok(metadata) if metadata.file_type().is_symlink() => return true,
                Err(error) if !missing(&error) => return true,
                _ => {}
            }
        }
        return !matches!(read_live(path), Live::Absent);
    };
    let folder = dirname(path);
    let Ok(base) = crate::platform::canonicalize(dirname(&folder)) else { return true };
    let expected = join(&join(&base.to_string_lossy(), &basename(&folder)), &basename(path));
    if target.to_string_lossy() != expected {
        return true;
    }
    crate::platform::lstat(&target).map_or(true, |metadata| !metadata.is_file() || metadata.nlink() > 1)
}

fn redirected(path: &str) -> bool {
    let check = |path: &str, file: bool| match crate::platform::lstat(path) {
        Ok(metadata) => metadata.file_type().is_symlink() || file && metadata.is_file() && metadata.nlink() > 1,
        Err(error) => !missing(&error),
    };
    check(&dirname(path), false) || check(path, true)
}

enum Live {
    Absent,
    Unreadable,
    Text(String),
}

fn read_live(path: &str) -> Live {
    match std::fs::metadata(path) {
        Ok(metadata) if !metadata.is_file() || metadata.len() > SETTINGS_LIMIT => return Live::Unreadable,
        Ok(_) => {}
        Err(error) if missing(&error) => return Live::Absent,
        Err(_) => return Live::Unreadable,
    }
    match std::fs::read(path) {
        Ok(bytes) => Live::Text(String::from_utf8_lossy(&bytes).into_owned()),
        Err(error) if missing(&error) => Live::Absent,
        Err(_) => Live::Unreadable,
    }
}

fn parse_settings(text: &str) -> Option<Map<String, Value>> {
    if text.trim_matches(|ch: char| ch.is_whitespace() || ch == '\u{feff}').is_empty() {
        return Some(Map::new());
    }
    match serde_json::from_str::<Value>(text.strip_prefix('\u{feff}').unwrap_or(text)).map(js_ordered) {
        Ok(Value::Object(settings)) => Some(settings),
        _ => None,
    }
}

enum Strict {
    On,
    Off,
    Word(&'static str),
}

impl Strict {
    fn value(&self) -> Value {
        match self {
            Strict::On => Value::Bool(true),
            Strict::Off => Value::Bool(false),
            Strict::Word(word) => Value::String((*word).into()),
        }
    }
}

const RULE_LISTS: [&[&str]; 12] = [
    &["permissions", "deny"],
    &["permissions", "ask"],
    &["sandbox", "filesystem", "denyRead"],
    &["sandbox", "filesystem", "denyWrite"],
    &["sandbox", "network", "deniedDomains"],
    &["permissions", "allow"],
    &["permissions", "additionalDirectories"],
    &["sandbox", "filesystem", "allowRead"],
    &["sandbox", "filesystem", "allowWrite"],
    &["sandbox", "network", "allowedDomains"],
    &["sandbox", "network", "allowUnixSockets"],
    &["sandbox", "excludedCommands"],
];

const KEPT_WHEN_STRICT: [(&[&str], Strict); 22] = [
    (&["sandbox", "failIfUnavailable"], Strict::On),
    (&["sandbox", "autoAllowBashIfSandboxed"], Strict::Off),
    (&["sandbox", "allowUnsandboxedCommands"], Strict::Off),
    (&["sandbox", "enableWeakerNestedSandbox"], Strict::Off),
    (&["sandbox", "enableWeakerNetworkIsolation"], Strict::Off),
    (&["sandbox", "allowAppleEvents"], Strict::Off),
    (&["sandbox", "allowNestedUserNamespaces"], Strict::Off),
    (&["sandbox", "network", "allowManagedDomainsOnly"], Strict::On),
    (&["sandbox", "network", "strictAllowlist"], Strict::On),
    (&["sandbox", "network", "allowAllUnixSockets"], Strict::Off),
    (&["sandbox", "network", "allowLocalBinding"], Strict::Off),
    (&["sandbox", "filesystem", "allowManagedReadPathsOnly"], Strict::On),
    (&["sandbox", "filesystem", "disabled"], Strict::Off),
    (&["sandbox", "credentials", "allowPlaintextInject"], Strict::Off),
    (&["sandbox", "credentials", "sigv4", "streaming"], Strict::Word("deny")),
    (&["sandbox", "credentials", "sigv4", "presigned"], Strict::Word("deny")),
    (&["sandbox", "credentials", "sigv4", "sigv4a"], Strict::Word("deny")),
    (&["permissions", "blockReadsOutsideWorkingDirectories"], Strict::On),
    (&["disableAutoMode"], Strict::Word("disable")),
    (&["permissions", "disableAutoMode"], Strict::Word("disable")),
    (&["useAutoModeDuringPlan"], Strict::Off),
    (&["remoteTools", "allowUnattendedServing"], Strict::Off),
];

fn lookup<'v>(settings: &'v Map<String, Value>, path: &[&str]) -> Option<&'v Value> {
    let (first, rest) = path.split_first()?;
    rest.iter().try_fold(settings.get(*first)?, |value, key| value.as_object()?.get(*key))
}

fn place(root: &mut Map<String, Value>, path: &[&str], value: Value) {
    let Some((last, parents)) = path.split_last() else { return };
    let mut at = root;
    for key in parents {
        let entry = at.entry(key.to_string()).or_insert_with(|| Value::Object(Map::new()));
        if !entry.is_object() {
            *entry = Value::Object(Map::new());
        }
        let Value::Object(next) = entry else { return };
        at = next;
    }
    at.insert(last.to_string(), value);
}

fn projection(settings: &Map<String, Value>) -> String {
    let mut kept = Map::new();
    for path in RULE_LISTS {
        if let Some(rules @ Value::Array(_)) = lookup(settings, path) {
            place(&mut kept, path, rules.clone());
        }
    }
    for (path, strict) in &KEPT_WHEN_STRICT {
        let value = strict.value();
        if lookup(settings, path) == Some(&value) {
            place(&mut kept, path, value);
        }
    }
    let credentials = ["sandbox", "credentials", "files"];
    if let Some(Value::Array(files)) = lookup(settings, &credentials) {
        if !files.is_empty() {
            let denied = files
                .iter()
                .map(|file| {
                    let mut entry = Map::new();
                    if let Some(path) = file.get("path") {
                        entry.insert("path".into(), path.clone());
                    }
                    entry.insert("mode".into(), Value::String("deny".into()));
                    Value::Object(entry)
                })
                .collect();
            place(&mut kept, &credentials, Value::Array(denied));
        }
    }
    format!("{}\n", serde_json::to_string_pretty(&Value::Object(kept)).unwrap_or_default())
}

fn canonical_live(path: &str) -> Result<Option<String>, ()> {
    match read_live(path) {
        Live::Absent => Ok(None),
        Live::Unreadable => Err(()),
        Live::Text(text) => parse_settings(&normalize_text(&text)).map(|settings| Some(projection(&settings))).ok_or(()),
    }
}

enum Scan {
    Nothing,
    Unreadable,
    Waiting(Waiting),
}

fn scan_own(store: &Store, slot: Slot, path: &str) -> Scan {
    let record = store.file(path);
    if matches!(record, Record::None) {
        return Scan::Nothing;
    }
    let Ok(live) = canonical_live(path) else { return Scan::Unreadable };
    let unreadable = |live| Scan::Waiting(Waiting { slot, path: path.to_string(), accepted: None, live, note: Note::RecordUnreadable });
    let accepted = match &record {
        Record::Found(FileRecord { text: Some(text), .. }) => match parse_settings(text) {
            Some(settings) => Some(projection(&settings)),
            None => return unreadable(live),
        },
        Record::Found(_) => None,
        _ => return unreadable(live),
    };
    let empty = "{}\n";
    if accepted.as_deref().unwrap_or(empty) == live.as_deref().unwrap_or(empty) {
        return Scan::Nothing;
    }
    Scan::Waiting(Waiting { slot, path: path.to_string(), accepted, live, note: Note::Changed })
}

struct ProjectScan {
    files: Vec<Waiting>,
    unreadable: Vec<String>,
    linked: Vec<String>,
}

fn scan_project(store: &Store, slots: &Slots) -> ProjectScan {
    let mut scan = ProjectScan { files: Vec::new(), unreadable: Vec::new(), linked: Vec::new() };
    let folder = store.folder(&slots.key);
    for (slot, path) in slots.paths() {
        if slots.linked_away.contains(&slot) || redirected(&path) {
            scan.linked.push(path);
            continue;
        }
        let read = read_live(&path);
        if redirected(&path) {
            scan.linked.push(path);
            continue;
        }
        let live = match read {
            Live::Unreadable => {
                scan.unreadable.push(path);
                continue;
            }
            Live::Absent => None,
            Live::Text(text) => Some(normalize_text(&text)),
        };
        let recorded = match &folder {
            Record::Found(record) => record.get(slot).clone(),
            _ => Some(path.clone()),
        };
        let accepted = match (&folder, &recorded) {
            (Record::Unreadable, _) => Record::Unreadable,
            (_, None) => Record::None,
            (_, Some(recorded)) => store.file(recorded),
        };
        let waiting = |accepted, note| Waiting { slot, path: path.clone(), accepted, live: live.clone(), note };
        match accepted {
            Record::Unreadable => scan.files.push(waiting(None, Note::RecordUnreadable)),
            Record::None => {
                if matches!(folder, Record::Found(_)) && live.is_some() {
                    scan.files.push(waiting(None, Note::NewHere));
                }
            }
            Record::Found(record) => {
                if sha256(live.as_deref()) == record.sha256 {
                    continue;
                }
                let note = if recorded.as_deref().is_some_and(|recorded| recorded != path) { Note::Moved } else { Note::Changed };
                scan.files.push(waiting(record.text, note));
            }
        }
    }
    let known = |path: &String| !matches!(folder, Record::None) || !matches!(store.file(path), Record::None);
    scan.unreadable.retain(known);
    scan.linked.retain(known);
    scan
}

struct Gate {
    runner: HookRunner,
    session_id: String,
    transcript_path: String,
    cwd: String,
}

impl Gate {
    fn load(config_home: &str, cwd: &str) -> Gate {
        let folder = Path::new(cwd);
        let hooks = config::session_hooks(folder, &config::load_settings(folder, None, Some("user"), false));
        let session_id = uuid::Uuid::new_v4().to_string();
        let projects = crate::cmd_purge::folder_name_override().unwrap_or_else(|| crate::cmd_purge::project_folder_name(cwd));
        let transcript_path = join(&join(&join(config_home, "projects"), &projects), &format!("{session_id}.jsonl"));
        let runner = HookRunner::new(hooks, folder.to_path_buf(), true).gated_by_trust(true, folder);
        Gate { runner, session_id, transcript_path, cwd: cwd.to_string() }
    }

    fn blocked(&self, source: &str, copy: &str) -> bool {
        if self.runner.eligible_commands(HookEvent::ConfigChange, Some(source)).next().is_none() {
            return false;
        }
        let payload = json!({
            "session_id": self.session_id,
            "transcript_path": self.transcript_path,
            "cwd": self.cwd,
            "hook_event_name": "ConfigChange",
            "source": source,
            "file_path": copy,
        });
        let run = || {
            let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().ok()?;
            Some(runtime.block_on(self.runner.run_event(HookEvent::ConfigChange, Some(source), "", &payload)).blocking.is_some())
        };
        std::thread::scope(|scope| scope.spawn(run).join().ok().flatten().unwrap_or(false))
    }
}

struct Fault {
    code: String,
    message: String,
}

impl Fault {
    fn io(error: &std::io::Error, syscall: &str, path: &str) -> Fault {
        Fault { code: error_code(error), message: node_error(error, syscall, path) }
    }
}

fn accepted_now(store: &Store, slots: &Slots, file: &Waiting) -> Option<String> {
    if file.slot.own() {
        return match scan_own(store, file.slot, &file.path) {
            Scan::Waiting(waiting) => waiting.accepted,
            _ => file.live.clone(),
        };
    }
    scan_project(store, slots).files.into_iter().find(|waiting| waiting.slot == file.slot).map_or_else(|| file.live.clone(), |waiting| waiting.accepted)
}

fn accept(store: &Store, slots: &Slots, gate: &Gate, file: &Waiting) -> Result<Outcome, Fault> {
    if accepted_now(store, slots, file) != file.accepted {
        return Ok(Outcome::Conflict);
    }
    if let Some(outcome) = store.stage(&file.path, file.live.as_deref().unwrap_or(""), |copy| gate.blocked(file.slot.source(), copy))? {
        return Ok(outcome);
    }
    if accepted_now(store, slots, file) != file.accepted {
        return Ok(Outcome::Conflict);
    }
    if file.slot.own() {
        if canonical_live(&file.path) != Ok(file.live.clone()) {
            return Ok(Outcome::Conflict);
        }
        store.record_file(&file.path, file.live.as_deref())?;
        return Ok(Outcome::Applied);
    }
    if redirected(&file.path) {
        return Ok(Outcome::Redirected);
    }
    let now = match read_live(&file.path) {
        Live::Unreadable => return Ok(Outcome::Conflict),
        Live::Absent => None,
        Live::Text(text) => Some(normalize_text(&text)),
    };
    if now != file.live {
        return Ok(Outcome::Conflict);
    }
    if redirected(&file.path) {
        return Ok(Outcome::Redirected);
    }
    store.record_file(&file.path, file.live.as_deref())?;
    match store.folder(&slots.key) {
        Record::Unreadable => store.record_folder(&slots.key, &slots.folder())?,
        Record::Found(mut folder) if folder.get(file.slot).as_deref() != Some(file.path.as_str()) => {
            *folder.get_mut(file.slot) = Some(file.path.clone());
            store.record_folder(&slots.key, &folder)?;
        }
        _ => {}
    }
    Ok(Outcome::Applied)
}

enum Record<T> {
    None,
    Unreadable,
    Found(T),
}

struct FileRecord {
    text: Option<String>,
    sha256: Option<String>,
}

struct FolderRecord {
    project: Option<String>,
    local: Option<String>,
    legacy: Option<String>,
}

impl FolderRecord {
    fn get(&self, slot: Slot) -> &Option<String> {
        match slot {
            Slot::Local => &self.local,
            Slot::Legacy => &self.legacy,
            _ => &self.project,
        }
    }

    fn get_mut(&mut self, slot: Slot) -> &mut Option<String> {
        match slot {
            Slot::Local => &mut self.local,
            Slot::Legacy => &mut self.legacy,
            _ => &mut self.project,
        }
    }
}

struct Store {
    dir: String,
}

fn digest(key: &str) -> String {
    let folded = crate::unicode_norm::nfc(key).to_lowercase().replace('\u{131}', "i").replace('\u{17f}', "s");
    let hash = Sha256::digest(folded.as_bytes());
    hash.iter().map(|byte| format!("{byte:02x}")).collect::<String>()[..32].to_string()
}

fn sha256(text: Option<&str>) -> Option<String> {
    text.map(|text| Sha256::digest(text.as_bytes()).iter().map(|byte| format!("{byte:02x}")).collect())
}

fn seen(record: &str) -> String {
    format!("{}.seen", record.strip_suffix(".jsonl").unwrap_or(record))
}

fn create_new(path: &str, content: &[u8]) -> std::io::Result<()> {
    std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(path)?.write_all(content)
}

impl Store {
    fn settings_record(&self, path: &str) -> String {
        join(&self.dir, &format!("accepted-settings-{}.jsonl", digest(&resolve(path))))
    }

    fn folder_record(&self, key: &str) -> String {
        join(&self.dir, &format!("accepted-folder-{}.jsonl", digest(key)))
    }

    fn first_line(record: &str) -> Result<Option<Value>, ()> {
        let text = match std::fs::File::open(record).and_then(|mut file| {
            if file.metadata()?.len() > RECORD_LIMIT {
                return Err(crate::platform::errno_error(libc::EFBIG));
            }
            let mut bytes = Vec::new();
            file.read_to_end(&mut bytes)?;
            Ok(String::from_utf8_lossy(&bytes).into_owned())
        }) {
            Ok(text) => text,
            Err(error) if missing(&error) => {
                return match std::fs::symlink_metadata(seen(record)) {
                    Err(error) if missing(&error) => Ok(None),
                    _ => Err(()),
                };
            }
            Err(_) => return Err(()),
        };
        serde_json::from_str(text.split('\n').next().unwrap_or_default()).map(Some).map_err(|_| ())
    }

    fn file(&self, path: &str) -> Record<FileRecord> {
        let record = match Self::first_line(&self.settings_record(path)) {
            Ok(None) => return Record::None,
            Ok(Some(record)) => record,
            Err(()) => return Record::Unreadable,
        };
        let nullable = |key: &str| match record.get(key) {
            Some(Value::String(text)) => Some(Some(text.clone())),
            Some(Value::Null) => Some(None),
            _ => None,
        };
        let (Some(text), Some(sha)) = (nullable("text"), nullable("sha256")) else { return Record::Unreadable };
        let valid = record.get("v").and_then(Value::as_f64) == Some(1.0)
            && record.get("kind").and_then(Value::as_str) == Some("file")
            && record.get("path").and_then(Value::as_str).is_some_and(|recorded| resolve(recorded) == resolve(path))
            && record.get("at").is_some_and(Value::is_string)
            && record.get("by").and_then(Value::as_str).is_some_and(|by| matches!(by, "first_attach" | "own_write" | "person"))
            && sha.as_deref().is_none_or(|sha| sha.len() == 64 && sha.bytes().all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)))
            && sha256(text.as_deref()) == sha;
        if valid { Record::Found(FileRecord { text, sha256: sha }) } else { Record::Unreadable }
    }

    fn folder(&self, key: &str) -> Record<FolderRecord> {
        let record = match Self::first_line(&self.folder_record(key)) {
            Ok(None) => return Record::None,
            Ok(Some(record)) => record,
            Err(()) => return Record::Unreadable,
        };
        let nullable = |name: &str| match record.get(name) {
            Some(Value::String(text)) => Some(Some(text.clone())),
            Some(Value::Null) => Some(None),
            _ => None,
        };
        let (Some(project), Some(local), Some(legacy)) = (nullable("project"), nullable("local"), nullable("legacy")) else { return Record::Unreadable };
        let valid = record.get("v").and_then(Value::as_f64) == Some(1.0)
            && record.get("kind").and_then(Value::as_str) == Some("folder")
            && record.get("key").and_then(Value::as_str) == Some(key)
            && record.get("at").is_some_and(Value::is_string);
        if valid { Record::Found(FolderRecord { project, local, legacy }) } else { Record::Unreadable }
    }

    fn make_dir(&self) -> Result<(), Fault> {
        std::fs::DirBuilder::new().recursive(true).mode(0o700).create(&self.dir).map_err(|error| Fault::io(&error, "mkdir", &self.dir))
    }

    fn write(&self, record: &str, value: &Value) -> Result<(), Fault> {
        self.make_dir()?;
        let marker = seen(record);
        let marked = match create_new(&marker, b"") {
            Ok(()) => true,
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => false,
            Err(error) => return Err(Fault::io(&error, "open", &marker)),
        };
        let text = format!("{}\n", serde_json::to_string(value).unwrap_or_default());
        let copy = join(&self.dir, &format!(".{}.{}.tmp", basename(record), &uuid::Uuid::new_v4().simple().to_string()[..8]));
        let written = create_new(&copy, text.as_bytes())
            .map_err(|error| Fault::io(&error, "open", &copy))
            .and_then(|()| std::fs::rename(&copy, record).map_err(|error| Fault::io(&error, "rename", record)));
        if let Err(fault) = written {
            let _ = std::fs::remove_file(&copy);
            let is_file = |path: &str| match std::fs::symlink_metadata(path) {
                Ok(metadata) => metadata.is_file(),
                Err(error) => !missing(&error),
            };
            if marked && !is_file(record) {
                let _ = std::fs::remove_file(&marker);
                if is_file(record) {
                    let _ = create_new(&marker, b"");
                }
            }
            return Err(fault);
        }
        match create_new(&marker, b"") {
            Err(error) if error.kind() != std::io::ErrorKind::AlreadyExists => Err(Fault::io(&error, "open", &marker)),
            _ => Ok(()),
        }
    }

    fn record_file(&self, path: &str, text: Option<&str>) -> Result<(), Fault> {
        if text.is_some_and(|text| text.len() as u64 > SETTINGS_LIMIT) {
            return Err(Fault { code: String::new(), message: "accepted settings text exceeds the settings size limit".into() });
        }
        let at = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        self.write(&self.settings_record(path), &json!({"v": 1, "kind": "file", "path": path, "text": text, "sha256": sha256(text), "at": at, "by": "person"}))
    }

    fn record_folder(&self, key: &str, folder: &FolderRecord) -> Result<(), Fault> {
        let at = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        self.write(
            &self.folder_record(key),
            &json!({"v": 1, "kind": "folder", "key": key, "project": folder.project, "local": folder.local, "legacy": folder.legacy, "at": at}),
        )
    }

    fn stage(&self, path: &str, text: &str, blocked: impl FnOnce(&str) -> bool) -> Result<Option<Outcome>, Fault> {
        self.make_dir()?;
        self.sweep();
        let copy = join(&self.dir, &format!("{}{STAGING}{}.jsonl", basename(path), &uuid::Uuid::new_v4().simple().to_string()[..8]));
        create_new(&copy, text.as_bytes()).map_err(|error| Fault::io(&error, "open", &copy))?;
        let checked = (|| -> Result<Option<Outcome>, Fault> {
            let before = crate::platform::lstat(&copy).map_err(|error| Fault::io(&error, "lstat", &copy))?;
            if blocked(&copy) {
                return Ok(Some(Outcome::Blocked));
            }
            let mut file = match std::fs::OpenOptions::new().read(true).custom_flags(crate::platform::O_NOFOLLOW | crate::platform::O_NONBLOCK).open(&copy) {
                Ok(file) => file,
                Err(error) if missing(&error) || crate::platform::errno(&error) == Some(libc::ELOOP) => return Ok(Some(Outcome::Tampered)),
                Err(error) => return Err(Fault::io(&error, "open", &copy)),
            };
            let after = crate::platform::fstat(&file).map_err(|error| Fault::io(&error, "fstat", &copy))?;
            if !after.is_file() || after.nlink() != 1 || after.ino() != before.ino() || after.dev() != before.dev() || after.len() != before.len() {
                return Ok(Some(Outcome::Tampered));
            }
            let mut buf = [0; 8192];
            for expected in text.as_bytes().chunks(buf.len()) {
                let actual = &mut buf[..expected.len()];
                match file.read_exact(actual) {
                    Ok(()) if actual == expected => {}
                    Ok(()) => return Ok(Some(Outcome::Tampered)),
                    Err(error) if error.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(Some(Outcome::Tampered)),
                    Err(error) => return Err(Fault::io(&error, "read", &copy)),
                }
            }
            let extra = file.read(&mut buf[..1]).map_err(|error| Fault::io(&error, "read", &copy))?;
            Ok((extra != 0).then_some(Outcome::Tampered))
        })();
        let _ = std::fs::remove_file(&copy);
        checked
    }

    fn sweep(&self) {
        let Ok(entries) = std::fs::read_dir(&self.dir) else { return };
        let Some(cutoff) = SystemTime::now().checked_sub(STAGING_AGE) else { return };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let staged = name.rfind(STAGING).filter(|at| *at > 0).is_some_and(|at| {
                let rest = &name[at + STAGING.len()..];
                rest.len() == 14 && rest.ends_with(".jsonl") && rest[..8].bytes().all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
            });
            if !staged {
                continue;
            }
            let path = entry.path();
            match std::fs::symlink_metadata(&path) {
                Ok(metadata) if metadata.modified().is_ok_and(|modified| modified < cutoff) => {
                    let _ = if metadata.is_dir() { std::fs::remove_dir_all(&path) } else { std::fs::remove_file(&path) };
                }
                Ok(_) => {}
                Err(_) => return,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn hook_copy_rejects_a_pipe_replacement_without_reading_it() {
        let dir = std::env::temp_dir().join(format!("apply-settings-{}", uuid::Uuid::new_v4()));
        let store = Store { dir: dir.to_string_lossy().into_owned() };
        let mut writer = None;
        let outcome = store.stage("settings.json", "{}\n", |copy| {
            std::fs::remove_file(copy).unwrap();
            let name = std::ffi::CString::new(copy).unwrap();
            assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
            writer = Some(std::fs::OpenOptions::new().read(true).write(true).custom_flags(crate::platform::O_NONBLOCK).open(copy).unwrap());
            false
        });
        drop(writer);
        std::fs::remove_dir(&dir).unwrap();
        assert!(matches!(outcome, Ok(Some(Outcome::Tampered))));
    }
}
