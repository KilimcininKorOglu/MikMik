use std::collections::{HashMap, HashSet, VecDeque};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

const KEY: &str = "additionalDirectoryConfigRoots";
const CONFIG_ENTRIES: [&str; 5] = ["skills", "commands", "agents", "settings.json", "settings.local.json"];
const SKIPPED_IN_SKILLS: [&str; 4] = ["node_modules", ".venv", "venv", ".git"];
const MOST_ENTRIES: usize = 20_000;
const FRESH: Duration = Duration::from_millis(2000);
const MOST_HOPS: usize = 40;

#[derive(Clone, Copy, Debug, PartialEq)]
struct Identity {
    dev: u64,
    ino: u64,
    born: Option<std::time::SystemTime>,
}

#[derive(Clone, Debug)]
struct Entry {
    key: PathBuf,
    named: String,
    root: Option<PathBuf>,
    identity: Option<Identity>,
}

#[derive(Clone, Debug, PartialEq)]
struct Shortfall {
    reads: &'static str,
    reason: &'static str,
    entries_withheld: Option<usize>,
}

#[derive(Clone, Debug, PartialEq)]
struct Left {
    path: PathBuf,
    reason: &'static str,
    code: String,
}

#[derive(Default)]
struct State {
    built_from: Option<Value>,
    entries: HashMap<PathBuf, Entry>,
    shortfalls: HashMap<PathBuf, Shortfall>,
    scans: HashMap<PathBuf, (Instant, String, Vec<Left>)>,
    withheld: HashMap<PathBuf, Vec<PathBuf>>,
    warned: HashSet<String>,
}

static STATE: Mutex<Option<State>> = Mutex::new(None);

fn with_state<T>(work: impl FnOnce(&mut State) -> T) -> T {
    let mut guard = STATE.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    work(guard.get_or_insert_with(State::default))
}

fn warn(state: &mut State, once: Option<String>, message: &str) {
    if let Some(once) = once {
        if !state.warned.insert(once) {
            return;
        }
    }
    crate::skills::debug_log_at("WARN", message);
}

fn network(path: &str) -> bool {
    path.starts_with("\\\\") || path.starts_with("//")
}

fn resolved(path: &Path) -> PathBuf {
    let cwd = std::env::current_dir().unwrap_or_default();
    crate::config::normalize_lexically(&cwd.join(path))
}

fn real(path: &Path) -> Option<PathBuf> {
    crate::platform::canonicalize(path).ok()
}

#[cfg(unix)]
fn identity(path: &Path) -> Option<Identity> {
    use std::os::unix::fs::MetadataExt;
    let meta = std::fs::symlink_metadata(path).ok()?;
    Some(Identity { dev: meta.dev(), ino: meta.ino(), born: meta.created().ok() })
}

#[cfg(not(unix))]
fn identity(path: &Path) -> Option<Identity> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    Some(Identity { dev: 0, ino: 0, born: meta.created().ok() })
}

#[cfg(unix)]
fn hard_linked(meta: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    meta.is_file() && meta.nlink() > 1
}

#[cfg(not(unix))]
fn hard_linked(_meta: &std::fs::Metadata) -> bool {
    false
}

fn root_of(named: &str) -> Option<PathBuf> {
    if named.is_empty() || !Path::new(named).is_absolute() || network(named) {
        return None;
    }
    real(&resolved(Path::new(named))).filter(|real| !network(&real.to_string_lossy()))
}

fn flag_value() -> Option<Value> {
    crate::config::settings_sources().into_iter().rev().find(|(source, _)| source == "flagSettings").and_then(|(_, doc)| doc.get(KEY).cloned())
}

fn dropped() -> bool {
    let (Some(text), _, _) = crate::config::launch_settings() else { return false };
    let text = if text.trim_start().starts_with('{') { text } else { std::fs::read_to_string(&text).unwrap_or_default() };
    text.contains(KEY) && !crate::config::settings_sources().iter().any(|(source, _)| source == "flagSettings")
}

fn refresh(state: &mut State) {
    let value = flag_value();
    if state.built_from == value {
        return;
    }
    let previous = std::mem::take(&mut state.entries);
    state.shortfalls.clear();
    state.scans.clear();
    if value.as_ref().is_some_and(|value| !value.is_null() && !value.is_object()) {
        warn(state, Some("malformed".into()), "additionalDirectoryConfigRoots: the value the host sent is not an object, so it names nothing: an added folder no earlier entry named supplies its own configuration");
    }
    let map = value.as_ref().and_then(Value::as_object).cloned().unwrap_or_default();
    let mut seen = HashSet::new();
    for (key, named) in map {
        let named = named.as_str().unwrap_or_default().to_string();
        if !Path::new(&key).is_absolute() {
            state.entries.insert(PathBuf::from(&key), Entry { key: PathBuf::from(&key), named, root: None, identity: None });
            warn(state, None, "additionalDirectoryConfigRoots: a key is not an absolute path, so it names no added folder");
            continue;
        }
        let key = resolved(Path::new(&key));
        if !seen.insert(key.clone()) {
            continue;
        }
        let kept = previous.get(&key).filter(|entry| entry.key == key && entry.named == named);
        let entry = match kept {
            Some(entry) => entry.clone(),
            None => {
                let root = root_of(&named);
                let identity = root.as_deref().and_then(identity);
                match &root {
                    None => {
                        let why = if named.is_empty() {
                            "is empty or not a string"
                        } else if !Path::new(&named).is_absolute() {
                            "is not an absolute path"
                        } else if network(&named) {
                            "is a network path"
                        } else {
                            "does not resolve to a local path that exists"
                        };
                        warn(state, None, &format!("additionalDirectoryConfigRoots: the root named for added folder {} {why}, so that folder supplies no skills, commands, agents or plugin settings", key.display()));
                    }
                    Some(root) => crate::skills::debug_log_line(&format!(
                        "additionalDirectoryConfigRoots: added folder {} takes its skills, commands, agents and plugin settings from {} (none, if that is not a readable directory)",
                        key.display(), root.display()
                    )),
                }
                Entry { key: key.clone(), named, root, identity }
            }
        };
        if let Some(real_key) = real(&key).filter(|real_key| *real_key != key) {
            state.entries.entry(real_key).or_insert_with(|| entry.clone());
        }
        state.entries.insert(key, entry);
    }
    let added: Vec<PathBuf> = crate::mcp::workspace_roots().iter().map(|dir| resolved(dir)).collect();
    let keys: Vec<PathBuf> = state.entries.values().map(|entry| entry.key.clone()).collect::<HashSet<_>>().into_iter().collect();
    for key in keys.iter().filter(|key| key.is_absolute()) {
        if !added.iter().any(|dir| lookup(state, dir).is_some_and(|entry| entry.key == *key)) {
            crate::skills::debug_log_line(&format!("additionalDirectoryConfigRoots: {} is not an added folder now; its entry is held for when it is", key.display()));
        }
    }
    state.built_from = value;
}

fn lookup(state: &State, dir: &Path) -> Option<Entry> {
    let key = resolved(dir);
    state.entries.get(&key).or_else(|| real(&key).and_then(|real| state.entries.get(&real))).filter(|entry| entry.key.is_absolute()).cloned()
}

fn unmoved(entry: &Entry) -> bool {
    let Some(root) = &entry.root else { return true };
    real(root).as_ref() == Some(root) && identity(root).is_some_and(|now| Some(now) == entry.identity)
}

fn sandbox_writable() -> Vec<PathBuf> {
    if !crate::sandbox::Policy::session().active() {
        return Vec::new();
    }
    let cwd = std::env::current_dir().unwrap_or_default();
    let mut out = vec![cwd];
    out.extend(crate::mcp::workspace_roots());
    for (_, doc) in crate::config::settings_sources() {
        for pointer in ["/permissions/additionalDirectories", "/sandbox/filesystem/allowWrite"] {
            for spelled in doc.pointer(pointer).and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str) {
                out.push(PathBuf::from(glob_base(spelled)));
            }
        }
    }
    let mut both: Vec<PathBuf> = out.iter().map(|dir| resolved(dir)).collect();
    both.extend(out.iter().filter_map(|dir| real(dir)));
    both
}

fn glob_base(spelled: &str) -> String {
    let parts: Vec<&str> = spelled.split('/').collect();
    let kept: Vec<&str> = parts.iter().take_while(|part| !part.contains(['*', '?', '[', ']', '{', '}'])).copied().collect();
    let joined = kept.join("/");
    let trimmed = joined.trim_end_matches('/');
    if trimmed.is_empty() { "/".to_string() } else { trimmed.to_string() }
}

fn link_target(link: &Path, root: &Path, writable: &[PathBuf]) -> Result<Option<PathBuf>, ()> {
    let mut at = real(link.parent().unwrap_or(Path::new("/"))).ok_or(())?;
    let mut pending: VecDeque<String> = VecDeque::from([link.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default()]);
    let mut hops = 0;
    let mut absent = false;
    let leaves = |path: &Path| !(path.starts_with(root) || root.starts_with(path)) || writable.iter().any(|dir| path.starts_with(dir)) || network(&path.to_string_lossy());
    while let Some(part) = pending.pop_front() {
        if part.is_empty() || part == "." {
            continue;
        }
        if part == ".." {
            at.pop();
            continue;
        }
        let next = at.join(&part);
        if next != link && leaves(&next) {
            return Err(());
        }
        if absent {
            at = next;
            continue;
        }
        let meta = match std::fs::symlink_metadata(&next) {
            Ok(meta) => meta,
            Err(error) if error.kind() == ErrorKind::NotFound => {
                absent = true;
                at = next;
                continue;
            }
            Err(_) => return Err(()),
        };
        if !meta.file_type().is_symlink() {
            at = next;
            continue;
        }
        hops += 1;
        let target = std::fs::read_link(&next).map_err(|_| ())?;
        if hops > MOST_HOPS || target.as_os_str().is_empty() {
            return Err(());
        }
        if target.is_absolute() {
            if network(&target.to_string_lossy()) {
                return Err(());
            }
            at = PathBuf::from("/");
        }
        let mut parts: VecDeque<String> = target.components().filter_map(|part| match part {
            std::path::Component::Normal(part) => Some(part.to_string_lossy().into_owned()),
            std::path::Component::ParentDir => Some("..".into()),
            _ => None,
        }).collect();
        parts.extend(pending.drain(..));
        pending = parts;
    }
    if !at.starts_with(root) || writable.iter().any(|dir| dir.starts_with(&at)) {
        return Err(());
    }
    Ok((!absent).then_some(at))
}

struct Folder {
    dir: PathBuf,
    reader: PathBuf,
    deep: bool,
    in_skills: bool,
    top: bool,
    withheld_as: Option<PathBuf>,
}

fn scan(root: &Path, config: &Path, writable: &[PathBuf]) -> Vec<Left> {
    let code = |error: &std::io::Error| crate::node_path::error_code(error);
    let mut left = Vec::new();
    let mut queue: VecDeque<Folder> = ["skills", "commands", "agents"].into_iter().map(|kind| Folder {
        dir: config.join(kind),
        reader: config.join(kind),
        deep: kind != "skills",
        in_skills: kind == "skills",
        top: true,
        withheld_as: None,
    }).collect();
    let mut visited = HashSet::new();
    let mut count = 0;
    while let Some(mut folder) = queue.pop_front() {
        if !visited.insert(folder.reader.clone()) {
            continue;
        }
        let entries: Vec<(String, bool, bool)> = match std::fs::read_dir(&folder.dir) {
            Ok(entries) => entries.filter_map(Result::ok).map(|entry| {
                let kind = entry.file_type().ok();
                (entry.file_name().to_string_lossy().into_owned(), kind.is_some_and(|kind| kind.is_symlink()), kind.is_some_and(|kind| kind.is_dir()))
            }).collect(),
            Err(error) => {
                if !matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) {
                    left.push(Left { path: folder.withheld_as.clone().unwrap_or(folder.reader.clone()), reason: "unreadable", code: code(&error) });
                }
                continue;
            }
        };
        if folder.withheld_as.is_none() && !folder.top && entries.iter().any(|(name, _, _)| name.eq_ignore_ascii_case("skill.md")) {
            folder.withheld_as = Some(folder.reader.clone());
        }
        count += entries.len();
        if count > MOST_ENTRIES {
            for pending in std::iter::once(&folder).chain(queue.iter()) {
                left.push(Left { path: pending.withheld_as.clone().unwrap_or(pending.reader.clone()), reason: "too_many", code: String::new() });
            }
            return left;
        }
        for (name, is_link, is_dir) in entries {
            let reader = folder.reader.join(&name);
            let shown = folder.withheld_as.clone().unwrap_or(reader.clone());
            let mut at = folder.dir.join(&name);
            if is_link {
                match link_target(&at, root, writable) {
                    Err(()) => {
                        left.push(Left { path: shown, reason: "link", code: String::new() });
                        continue;
                    }
                    Ok(None) => continue,
                    Ok(Some(target)) => at = target,
                }
            }
            if folder.deep {
                let meta = if is_dir { None } else {
                    match std::fs::symlink_metadata(&at) {
                        Ok(meta) => Some(meta),
                        Err(error) => {
                            if !matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) {
                                left.push(Left { path: shown, reason: "unreadable", code: code(&error) });
                            }
                            continue;
                        }
                    }
                };
                if meta.as_ref().is_none_or(std::fs::Metadata::is_dir) {
                    if folder.in_skills && SKIPPED_IN_SKILLS.contains(&name.as_str()) {
                        continue;
                    }
                    queue.push_back(Folder { dir: at, reader, deep: true, in_skills: folder.in_skills, top: false, withheld_as: folder.withheld_as.clone() });
                } else if meta.as_ref().is_some_and(hard_linked) && (folder.withheld_as.is_some() || name.ends_with(".md")) {
                    left.push(Left { path: shown, reason: "link", code: String::new() });
                }
            } else if is_dir || is_link {
                let skill = at.join("SKILL.md");
                let linked = match std::fs::symlink_metadata(&skill) {
                    Ok(meta) if hard_linked(&meta) => {
                        left.push(Left { path: reader.join("SKILL.md"), reason: "link", code: String::new() });
                        continue;
                    }
                    Ok(meta) => meta.file_type().is_symlink(),
                    Err(error) => {
                        if !matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) {
                            left.push(Left { path: reader.clone(), reason: "unreadable", code: code(&error) });
                        }
                        continue;
                    }
                };
                if linked {
                    let target = link_target(&skill, root, writable);
                    let shared = match &target {
                        Ok(Some(target)) => match std::fs::symlink_metadata(target) {
                            Ok(meta) => hard_linked(&meta),
                            Err(error) => error.kind() != ErrorKind::NotFound,
                        },
                        _ => false,
                    };
                    if target.is_err() || shared {
                        left.push(Left { path: reader.join("SKILL.md"), reason: "link", code: String::new() });
                        continue;
                    }
                }
                queue.push_back(Folder { dir: at, reader: reader.clone(), deep: true, in_skills: true, top: false, withheld_as: Some(reader) });
            }
        }
    }
    left
}

fn read_root(state: &mut State, entry: &Entry) -> Option<PathBuf> {
    let Some(root) = entry.root.clone() else {
        state.shortfalls.insert(entry.key.clone(), Shortfall { reads: "nothing", reason: "root_unusable", entries_withheld: None });
        return None;
    };
    let nothing = |state: &mut State, reason: &'static str| -> Option<PathBuf> {
        state.shortfalls.insert(entry.key.clone(), Shortfall { reads: "nothing", reason, entries_withheld: None });
        None
    };
    if !unmoved(entry) {
        warn(state, Some(format!("moved:{}", root.display())), &format!("additionalDirectoryConfigRoots: {} is gone, or a symbolic link or another directory now stands at it or at a folder above it, so it supplies no skills, commands, agents or plugin settings until the original folder is back at that path", root.display()));
        return nothing(state, "root_moved");
    }
    let writable = sandbox_writable();
    if let Some(around) = writable.iter().find(|dir| **dir != root && root.starts_with(dir)) {
        warn(state, Some(format!("inside:{}", root.display())), &format!("additionalDirectoryConfigRoots: {} lies inside {}, which a sandboxed command may write, so it supplies no skills, commands, agents or plugin settings", root.display(), around.display()));
        if std::fs::symlink_metadata(root.join(".claude")).is_ok_and(|meta| meta.is_dir()) {
            return nothing(state, "inside_writable");
        }
        state.shortfalls.remove(&entry.key);
        return None;
    }
    let config = root.join(".claude");
    for path in std::iter::once(config.clone()).chain(CONFIG_ENTRIES.iter().map(|name| config.join(name))) {
        match std::fs::symlink_metadata(&path) {
            Ok(meta) if meta.file_type().is_symlink() || hard_linked(&meta) => {
                warn(state, Some(format!("linked:{}", path.display())), &format!("additionalDirectoryConfigRoots: {} is a symbolic link, or a file with another hard link, so {} supplies no skills, commands, agents or plugin settings to the added folders it is named for (put a plain folder or file there instead)", path.display(), root.display()));
                return nothing(state, "entry_is_link");
            }
            Ok(_) => {}
            Err(error) if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
                if path == config {
                    state.shortfalls.remove(&entry.key);
                    return Some(root);
                }
            }
            Err(error) => {
                let code = crate::node_path::error_code(&error);
                warn(state, Some(format!("unreadable:{}", path.display())), &format!("additionalDirectoryConfigRoots: {} cannot be examined ({code}), so {} supplies no skills, commands, agents or plugin settings until it can be read", path.display(), root.display()));
                return nothing(state, "unreadable");
            }
        }
    }
    let folders = writable.iter().map(|dir| dir.to_string_lossy().into_owned()).collect::<Vec<_>>().join("\0");
    let fresh = state.scans.get(&root).filter(|(at, seen, _)| at.elapsed() <= FRESH && *seen == folders).map(|(_, _, left)| left.clone());
    let left = fresh.unwrap_or_else(|| {
        let left = scan(&root, &config, &writable);
        state.scans.insert(root.clone(), (Instant::now(), folders, left.clone()));
        left
    });
    state.withheld.insert(root.clone(), left.iter().map(|left| left.path.clone()).collect());
    if left.is_empty() {
        state.shortfalls.remove(&entry.key);
    } else {
        let reason = if left.iter().any(|left| left.reason == "link") {
            "entry_is_link"
        } else if left.iter().any(|left| left.reason == "too_many") {
            "too_many_entries"
        } else {
            "unreadable"
        };
        let distinct: HashSet<&PathBuf> = left.iter().map(|left| &left.path).collect();
        state.shortfalls.insert(entry.key.clone(), Shortfall { reads: "root_less_entries", reason, entries_withheld: Some(distinct.len()) });
    }
    for item in &left {
        let once = if item.reason == "too_many" { format!("too_many:{}", config.display()) } else { format!("entry:{}", item.path.display()) };
        let message = match item.reason {
            "link" => format!("additionalDirectoryConfigRoots: {} is, or holds, a symbolic link that leads or could be pointed outside {} or somewhere a sandboxed command may write, or a file with another hard link, so it is not loaded (the rest of that root's configuration is)", item.path.display(), root.display()),
            "too_many" => format!("additionalDirectoryConfigRoots: {} holds more than {MOST_ENTRIES} entries under skills, commands and agents, too many to check for links, so the folder being listed when the count passed it, and every folder not yet examined, are not loaded (the rest of that root's configuration is)", config.display()),
            _ => format!("additionalDirectoryConfigRoots: {} cannot be examined ({}), so nothing under it is loaded until it can be read", item.path.display(), item.code),
        };
        warn(state, Some(once), &message);
    }
    Some(root)
}

pub(crate) fn config_folder(dir: &Path, plain: impl Fn(&Path) -> bool) -> Option<PathBuf> {
    with_state(|state| {
        refresh(state);
        let mode = not_applied(state);
        pick(state, dir, mode, plain)
    })
}

fn pick(state: &mut State, dir: &Path, mode: Option<NotApplied>, plain: impl Fn(&Path) -> bool) -> Option<PathBuf> {
    let entry = if mode == Some(NotApplied::All) { None } else { lookup(state, dir) };
    match entry {
        Some(entry) => read_root(state, &entry),
        None if mode.is_some() => None,
        None => plain(dir).then(|| dir.to_path_buf()),
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum NotApplied {
    All,
    Unnamed,
}

fn not_applied(state: &mut State) -> Option<NotApplied> {
    let mode = if crate::spare::SPARE.roots_pending() { Some(NotApplied::All) } else if dropped() { Some(NotApplied::Unnamed) } else { None };
    if mode.is_some() {
        warn(state, Some("dropped".into()), "additionalDirectoryConfigRoots: settings carrying it did not apply, so added folders supply no skills, commands, agents or plugin settings: every one after a later request carrying it was not accepted (until one is) or while the flag settings are invalid; otherwise, the launch settings having been dropped, every one no valid entry names");
    }
    mode
}

pub(crate) fn withheld(path: &Path) -> bool {
    let folded = |path: &Path| path.to_string_lossy().to_lowercase();
    let lower = folded(path);
    let under = |left: &Path| {
        let prefix = folded(left);
        path.starts_with(left) || lower.strip_prefix(&prefix).is_some_and(|rest| rest.is_empty() || rest.starts_with(std::path::MAIN_SEPARATOR))
    };
    with_state(|state| state.withheld.values().flatten().any(|left| under(left)))
}

pub(crate) fn withheld_report() -> Vec<Value> {
    let dirs = crate::mcp::workspace_roots();
    if dirs.is_empty() {
        return Vec::new();
    }
    with_state(|state| {
        refresh(state);
        let mode = not_applied(state);
        dirs.iter().filter_map(|dir| {
            let shown = dir.to_string_lossy().into_owned();
            let entry = lookup(state, dir);
            if mode == Some(NotApplied::All) || (mode == Some(NotApplied::Unnamed) && entry.is_none()) {
                return Some(json!({"dir": shown, "root": null, "reads": "nothing", "reason": "settings_dropped"}));
            }
            let entry = entry?;
            read_root(state, &entry);
            let shortfall = state.shortfalls.get(&entry.key)?.clone();
            let mut row = json!({"dir": shown, "root": entry.root, "reads": shortfall.reads, "reason": shortfall.reason});
            if let Some(count) = shortfall.entries_withheld {
                row["entriesWithheld"] = json!(count);
            }
            Some(row)
        }).collect()
    })
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn tree() -> PathBuf {
        let base = std::env::temp_dir().join(format!("config-roots-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&base).unwrap();
        crate::platform::canonicalize(&base).unwrap()
    }

    #[test]
    fn links_leaving_a_root_and_hard_linked_files_are_withheld() {
        let base = tree();
        let root = base.join("checkout");
        let config = root.join(".claude");
        std::fs::create_dir_all(config.join("skills").join("plain")).unwrap();
        std::fs::write(config.join("skills").join("plain").join("SKILL.md"), "x").unwrap();
        std::fs::create_dir_all(base.join("elsewhere")).unwrap();
        std::fs::write(base.join("elsewhere").join("SKILL.md"), "x").unwrap();
        std::os::unix::fs::symlink(base.join("elsewhere"), config.join("skills").join("away")).unwrap();
        std::os::unix::fs::symlink(config.join("skills").join("plain"), config.join("skills").join("alias")).unwrap();
        std::fs::create_dir_all(config.join("commands")).unwrap();
        std::fs::write(base.join("deploy.md"), "x").unwrap();
        std::fs::hard_link(base.join("deploy.md"), config.join("commands").join("deploy.md")).unwrap();
        std::fs::write(config.join("commands").join("own.md"), "x").unwrap();
        let mut left = scan(&root, &config, &[]);
        left.sort_by(|a, b| a.path.cmp(&b.path));
        assert_eq!(left, vec![
            Left { path: config.join("commands").join("deploy.md"), reason: "link", code: String::new() },
            Left { path: config.join("skills").join("away"), reason: "link", code: String::new() },
        ]);
        let writable = vec![config.join("skills").join("plain").join("cache")];
        assert!(scan(&root, &config, &writable).iter().any(|left| left.path == config.join("skills").join("alias")));
        std::fs::remove_dir_all(base).ok();
    }

    #[test]
    fn a_root_must_be_an_absolute_local_existing_folder() {
        let base = tree();
        assert_eq!(root_of(&base.to_string_lossy()), Some(base.clone()));
        assert_eq!(root_of(""), None);
        assert_eq!(root_of("relative/checkout"), None);
        assert_eq!(root_of("//server/share"), None);
        assert_eq!(root_of(&base.join("missing").to_string_lossy()), None);
        assert_eq!(glob_base("/work/**/out"), "/work");
        assert_eq!(glob_base("/work/out/"), "/work/out");
        std::fs::remove_dir_all(base).ok();
    }

    #[test]
    fn a_refused_request_carrying_the_roots_leaves_every_added_folder_without_configuration() {
        let base = tree();
        let (named, unnamed, root) = (base.join("named"), base.join("unnamed"), base.join("root"));
        for dir in [&named, &unnamed, &root.join(".claude").join("skills")] {
            std::fs::create_dir_all(dir).unwrap();
        }
        let mut state = State::default();
        state.entries.insert(named.clone(), Entry { key: named.clone(), named: root.to_string_lossy().into_owned(), root: Some(root.clone()), identity: identity(&root) });
        assert_eq!(pick(&mut state, &named, None, |_| true), Some(root.clone()));
        assert_eq!(pick(&mut state, &unnamed, None, |_| true), Some(unnamed.clone()));
        assert_eq!(pick(&mut state, &named, Some(NotApplied::Unnamed), |_| true), Some(root.clone()));
        assert_eq!(pick(&mut state, &unnamed, Some(NotApplied::Unnamed), |_| true), None);
        assert_eq!(pick(&mut state, &named, Some(NotApplied::All), |_| true), None);
        assert_eq!(pick(&mut state, &unnamed, Some(NotApplied::All), |_| true), None);
        std::fs::remove_dir_all(base).ok();
    }
}
