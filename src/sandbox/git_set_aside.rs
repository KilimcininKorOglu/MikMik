use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::{Duration, Instant};

use parking_lot::Mutex;

const GATE: &str = "bot_protected_tengu_robust_island";
const SET_ASIDE: &str = ".claude-sandbox-quarantine-";
const LINK_LIMIT: usize = 50_000;
const FOLDER_BUDGET: Duration = Duration::from_millis(100);
const REF_READ: usize = 512;
const KEPT_REF_LINKS: usize = 1000;
const DENIED: [&str; 4] = ["hooks", "config", "worktrees", "objects/info/alternates"];
const CHAIN_GATE: &str = "bot_protected_tengu_dynamic_ocean";
const CHAIN_STARTS: [&str; 13] = [
    "HEAD",
    "ORIG_HEAD",
    "MERGE_HEAD",
    "CHERRY_PICK_HEAD",
    "REVERT_HEAD",
    "REBASE_HEAD",
    "BISECT_HEAD",
    "FETCH_HEAD",
    "AUTO_MERGE",
    "BISECT_EXPECTED_REV",
    "NOTES_MERGE_PARTIAL",
    "NOTES_MERGE_REF",
    "MERGE_AUTOSTASH",
];
const TOP_CHAIN_STARTS: [&str; 3] = ["refs/stash", "refs/bisect/bad", "refs/notes/commits"];
const CHAIN_LIMIT: usize = 5;
const CHAIN_BUDGET: Duration = Duration::from_millis(1000);
const PROCESS_NAMES_GATE: &str = "bot_protected_tengu_squishy_nebula";
const NOTES_WORKTREE_GATE: &str = "bot_protected_tengu_eager_goblet";
const NOTES_MERGE_WORKTREE: &str = "NOTES_MERGE_WORKTREE";
const RENAME_LIMIT: usize = 100;
const GITDIR_FILE_LIMIT: u64 = 65_536;
fn top_ref_name(name: &str) -> bool {
    name == "HEAD"
        || name.ends_with("_HEAD")
        || matches!(name, "AUTO_MERGE" | "BISECT_EXPECTED_REV" | "NOTES_MERGE_PARTIAL" | "NOTES_MERGE_REF" | "MERGE_AUTOSTASH")
}

fn set_aside_name(name: &str) -> bool {
    name.starts_with('.')
        && name
            .rsplit_once(SET_ASIDE)
            .is_some_and(|(_, hex)| hex.len() == 12 && hex.bytes().all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f')))
}

fn readable_ref(name: &str) -> bool {
    name.starts_with("refs/") && !name.contains("/.") && !name.contains(['\\', ':', '~', '\u{fffd}'])
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Found {
    folder: PathBuf,
    name: String,
    text: Option<String>,
    bytes: Option<Vec<u8>>,
    ref_file: bool,
    git_process: bool,
}

impl Found {
    fn path(&self) -> PathBuf {
        self.folder.join(&self.name)
    }
}

struct FirstLook {
    links: HashMap<PathBuf, Option<Vec<u8>>>,
    not_searched: Vec<PathBuf>,
    checkouts: Vec<PathBuf>,
}

#[derive(Default)]
struct State {
    first_looks: HashMap<PathBuf, FirstLook>,
    untold: bool,
}

static STATE: LazyLock<Mutex<State>> = LazyLock::new(Mutex::default);

fn enabled() -> bool {
    cfg!(unix) && crate::config::growthbook_safe_gate(GATE, true)
}

pub(crate) fn first_look_in<'a>(dirs: impl IntoIterator<Item = &'a Path>) {
    if !enabled() {
        return;
    }
    for dir in dirs {
        let git_dir = dir.join(".git");
        let is_dir = std::fs::symlink_metadata(&git_dir).is_ok_and(|meta| meta.is_dir());
        if !is_dir || STATE.lock().first_looks.contains_key(&git_dir) {
            continue;
        }
        let first = first_look(&git_dir);
        STATE.lock().first_looks.insert(git_dir, first);
    }
}

fn first_look(git_dir: &Path) -> FirstLook {
    let search = search(git_dir, Instant::now() + FOLDER_BUDGET, true, &[]);
    let links = search.found.into_iter().filter(|link| !link.ref_file).map(|link| (link.path(), link.bytes)).collect();
    FirstLook { links, not_searched: search.not_searched, checkouts: search.checkouts }
}

pub(crate) fn after_command() -> Vec<String> {
    if !enabled() {
        return Vec::new();
    }
    let dirs: Vec<PathBuf> = STATE.lock().first_looks.keys().cloned().collect();
    let mut moved = Vec::new();
    for git_dir in dirs {
        let Some(to_move) = ({
            let state = STATE.lock();
            state.first_looks.get(&git_dir).map(|first| new_entries(found_after(&git_dir, first), first))
        }) else {
            continue;
        };
        let (here, deleted) = set_aside(&git_dir, &to_move);
        if !here.is_empty() {
            crate::skills::debug_log_line(&format!(
                "[Sandbox] search of a git folder for new links: set aside {} in {}: {}",
                here.len(),
                git_dir.display(),
                here.iter().take(20).cloned().collect::<Vec<_>>().join("; ")
            ));
            crate::skills::debug_log_at("ERROR", &format!(
                "[Sandbox] Set aside {} link(s), or ref file(s) that git could be led to write through, in a git folder{}, so that git outside the sandbox does not follow them. First: {}. A link you made can be renamed back once no Claude Code process is using this repository, though one at git's temporary index, crash report or notes merge name may be taken again. A ref file can be renamed back once it holds a commit ID or names a ref git can read.",
                here.len(),
                if deleted > 0 { format!(" and deleted {deleted} more link(s)") } else { String::new() },
                here[0]
            ));
            STATE.lock().untold = true;
        }
        moved.extend(here);
    }
    moved
}

fn found_after(git_dir: &Path, first: &FirstLook) -> Vec<Found> {
    let skip: Vec<PathBuf> = first.not_searched.iter().chain(&first.checkouts).cloned().collect();
    let mut search = search(git_dir, Instant::now() + FOLDER_BUDGET, !first.checkouts.is_empty(), &skip);
    let mut found = at_git_process_names(git_dir);
    found.extend(chain_ends(git_dir, &search.worktrees, &mut search.not_searched));
    found.append(&mut search.found);
    found
}

pub(crate) fn told() -> Option<String> {
    let mut state = STATE.lock();
    if !std::mem::take(&mut state.untold) {
        return None;
    }
    Some(format!(
        "Claude Code renamed one or more entries in a .git folder so that git outside the sandbox does not follow them. Each now has a name like .<name>{SET_ASIDE}<hex> in the same folder. Past 100 in one folder, links at index.stash.<pid>, fast_import_crash_<pid> or NOTES_MERGE_WORKTREE are deleted, not renamed; that may not have happened here. If one was an ignore list, attributes file or hook, it no longer applies. If one was a branch or HEAD, that branch may be missing or at an older commit, and git may report no repository or use one in a folder above. Check before committing. Do not rename them back: tell the user."
    ))
}

#[derive(Default)]
struct Search {
    found: Vec<Found>,
    not_searched: Vec<PathBuf>,
    checkouts: Vec<PathBuf>,
    worktrees: Vec<PathBuf>,
}

fn search(git_dir: &Path, deadline: Instant, find_checkouts: bool, skip: &[PathBuf]) -> Search {
    let mut out = Search::default();
    let mut folders = vec![PathBuf::new()];
    let mut scratch = vec![0u8; REF_READ];
    while let Some(folder) = folders.pop() {
        if (Instant::now() > deadline && !folder.as_os_str().is_empty()) || out.found.len() >= LINK_LIMIT {
            folders.push(folder);
            break;
        }
        if skip.contains(&folder) {
            continue;
        }
        let Ok(entries) = std::fs::read_dir(git_dir.join(&folder)) else { continue };
        let entries: Vec<std::fs::DirEntry> = entries.flatten().collect();
        if find_checkouts && !folder.as_os_str().is_empty() && entries.iter().any(|entry| entry.file_name() == ".git") && is_checkout(git_dir, &folder) {
            out.checkouts.push(folder);
            continue;
        }
        if folder.parent() == Some(Path::new("worktrees")) {
            out.worktrees.push(folder.clone());
        }
        let refs = ref_names_in(&folder);
        for entry in entries {
            let Ok(kind) = entry.file_type() else { continue };
            let name = entry.file_name().to_string_lossy().into_owned();
            let path = entry.path();
            if kind.is_dir() {
                folders.push(folder.join(&name));
            } else if kind.is_symlink() {
                let target = std::fs::read_link(&path).ok();
                let bytes = target.as_ref().map(|target| {
                    #[cfg(unix)]
                    {
                        use std::os::unix::ffi::OsStrExt;
                        target.as_os_str().as_bytes().to_vec()
                    }
                    #[cfg(not(unix))]
                    {
                        target.to_string_lossy().into_owned().into_bytes()
                    }
                });
                let text = target.map(|target| target.to_string_lossy().into_owned());
                out.found.push(Found { folder: folder.clone(), name, text, bytes, ref_file: false, git_process: false });
            } else if is_fifo(&kind) {
                out.found.push(Found { folder: folder.clone(), name, text: None, bytes: Some(Vec::new()), ref_file: false, git_process: false });
            } else if kind.is_file() && refs(&name) && read_ref(&path, &mut scratch).is_some_and(|line| line.leaves) {
                out.found.push(Found { folder: folder.clone(), name, text: None, bytes: None, ref_file: true, git_process: false });
            }
        }
    }
    out.not_searched = folders;
    out
}

fn read_small_file(path: &Path) -> Option<String> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    if !meta.is_file() || meta.len() > GITDIR_FILE_LIMIT {
        return None;
    }
    std::fs::read_to_string(path).ok().map(|text| text.trim().to_string())
}

fn is_checkout(git_dir: &Path, folder: &Path) -> bool {
    let dot_git = git_dir.join(folder).join(".git");
    let Some(pointer) = read_small_file(&dot_git) else { return false };
    let name = pointer.rsplit(['/', '\\']).next().unwrap_or_default();
    if name.is_empty() || name.starts_with('.') {
        return false;
    }
    let worktree = git_dir.join("worktrees").join(name);
    let Some(back) = read_small_file(&worktree.join("gitdir")) else { return false };
    let named = lexical(&worktree.join(back));
    if named == dot_git {
        return true;
    }
    let same_name = named.file_name().zip(dot_git.file_name()).is_some_and(|(a, b)| a.eq_ignore_ascii_case(b));
    let (Some(named_parent), Some(parent)) = (named.parent(), dot_git.parent()) else { return false };
    let identity = |path: &Path| std::fs::symlink_metadata(path).ok().filter(|meta| meta.is_dir()).map(|meta| file_id(&meta));
    same_name && identity(named_parent).is_some_and(|id| Some(id) == identity(parent))
}

#[cfg(unix)]
fn file_id(meta: &std::fs::Metadata) -> (u64, u64) {
    use std::os::unix::fs::MetadataExt;
    (meta.dev(), meta.ino())
}

#[cfg(not(unix))]
fn file_id(_: &std::fs::Metadata) -> (u64, u64) {
    (0, 0)
}

fn lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for part in path.components() {
        match part {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    out
}

fn at_git_process_names(git_dir: &Path) -> Vec<Found> {
    let process_names = crate::config::growthbook_safe_gate(PROCESS_NAMES_GATE, true);
    let notes_worktree = cfg!(target_os = "linux") && crate::config::growthbook_safe_gate(NOTES_WORKTREE_GATE, true);
    if !process_names && !notes_worktree {
        return Vec::new();
    }
    let list = |folder: &Path| -> Vec<(String, std::fs::FileType)> {
        std::fs::read_dir(git_dir.join(folder))
            .map(|entries| entries.flatten().filter_map(|entry| Some((entry.file_name().to_string_lossy().into_owned(), entry.file_type().ok()?))).collect())
            .unwrap_or_default()
    };
    let top = list(Path::new(""));
    let mut folders = vec![(PathBuf::new(), top.clone())];
    for (name, kind) in &top {
        if kind.is_dir() && name.to_uppercase() == "WORKTREES" {
            for (worktree, kind) in list(Path::new(name)) {
                if kind.is_dir() {
                    let folder = Path::new(name).join(worktree);
                    let entries = list(&folder);
                    folders.push((folder, entries));
                }
            }
        }
    }
    let mut found = Vec::new();
    for (folder, entries) in folders {
        for (name, kind) in entries {
            let upper = name.to_uppercase();
            if !kind.is_file() && !kind.is_dir() && ((process_names && git_process_name(&upper)) || (notes_worktree && upper == NOTES_MERGE_WORKTREE)) {
                found.push(Found { folder: folder.clone(), name, text: None, bytes: None, ref_file: false, git_process: true });
            }
        }
    }
    found
}

fn git_process_name(upper: &str) -> bool {
    ["INDEX.STASH.", "FAST_IMPORT_CRASH_"]
        .iter()
        .filter_map(|prefix| upper.strip_prefix(prefix))
        .any(|digits| !digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit()))
}

fn chain_ends(git_dir: &Path, worktrees: &[PathBuf], not_searched: &mut Vec<PathBuf>) -> Vec<Found> {
    let mut found = Vec::new();
    if !crate::config::growthbook_safe_gate(CHAIN_GATE, true) {
        return found;
    }
    let mut scratch = vec![0u8; REF_READ];
    let mut budgets = [CHAIN_BUDGET, CHAIN_BUDGET];
    let mut real_dirs: HashSet<PathBuf> = HashSet::new();
    for base in std::iter::once(PathBuf::new()).chain(worktrees.iter().cloned()) {
        let which = usize::from(!base.as_os_str().is_empty());
        let started = Instant::now();
        let starts: Vec<&str> = if which == 0 { CHAIN_STARTS.iter().chain(&TOP_CHAIN_STARTS).copied().collect() } else { CHAIN_STARTS.to_vec() };
        for start in starts {
            let mut seen = HashSet::new();
            let mut at = Some(base.join(start));
            let mut step = 1;
            while let Some(path) = at.take() {
                if !seen.insert(path.clone()) {
                    break;
                }
                let name = path.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default();
                let folder = path.parent().map(Path::to_path_buf).unwrap_or_default();
                if started.elapsed() > budgets[which] {
                    not_searched.push(folder);
                    break;
                }
                if !folder.as_os_str().is_empty() && !real_dirs.contains(&folder) {
                    if !real_dir(git_dir, &folder) {
                        break;
                    }
                    real_dirs.insert(folder.clone());
                }
                let line = chain_step(git_dir, &path, &mut scratch, not_searched);
                let next = line.as_ref().and_then(|line| line.next.clone());
                if line.as_ref().is_some_and(|line| line.leaves) || (next.is_some() && step == CHAIN_LIMIT) {
                    found.push(Found { folder, name, text: None, bytes: None, ref_file: true, git_process: false });
                    break;
                }
                at = next.map(|next| if per_worktree_ref(&next) { base.join(&next) } else { PathBuf::from(next) });
                step += 1;
            }
        }
        budgets[which] = budgets[which].saturating_sub(started.elapsed());
    }
    found
}

fn per_worktree_ref(name: &str) -> bool {
    ["refs/bisect/", "refs/worktree/", "refs/rewritten/"].iter().any(|prefix| name.starts_with(prefix))
}

fn real_dir(git_dir: &Path, folder: &Path) -> bool {
    let mut at = git_dir.to_path_buf();
    folder.components().all(|part| {
        at.push(part);
        std::fs::symlink_metadata(&at).is_ok_and(|meta| meta.is_dir())
    })
}

fn chain_step(git_dir: &Path, path: &Path, scratch: &mut [u8], not_searched: &mut Vec<PathBuf>) -> Option<RefLine> {
    let full = git_dir.join(path);
    let meta = match std::fs::symlink_metadata(&full) {
        Ok(meta) => meta,
        Err(error) => {
            let gone = matches!(error.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory);
            if !gone {
                not_searched.push(path.parent().map(Path::to_path_buf).unwrap_or_default());
            }
            return None;
        }
    };
    if meta.file_type().is_symlink() {
        let text = std::fs::read_link(&full).ok()?.to_string_lossy().into_owned();
        return readable_ref(&text).then(|| RefLine { leaves: false, next: Some(text) });
    }
    if !meta.is_file() {
        return None;
    }
    read_ref(&full, scratch)
}

#[cfg(unix)]
fn is_fifo(kind: &std::fs::FileType) -> bool {
    use std::os::unix::fs::FileTypeExt;
    kind.is_fifo()
}

#[cfg(not(unix))]
fn is_fifo(_: &std::fs::FileType) -> bool {
    false
}

fn ref_names_in(folder: &Path) -> impl Fn(&str) -> bool {
    let parts: Vec<String> = folder.iter().map(|part| part.to_string_lossy().to_uppercase()).collect();
    let rest: &[String] = if parts.first().is_some_and(|part| part == "WORKTREES") { parts.get(2..).unwrap_or(&[]) } else { &parts };
    let first = rest.first().map(String::as_str).unwrap_or("");
    let under_refs = first == "REFS" || (first == "MODULES" && rest.iter().any(|part| part == "REFS"));
    let top = first.is_empty() || first == "MODULES";
    move |name: &str| if under_refs { !set_aside_name(name) } else { top && top_ref_name(name) }
}

#[derive(Debug, PartialEq)]
struct RefLine {
    leaves: bool,
    next: Option<String>,
}

fn read_ref(path: &Path, scratch: &mut [u8]) -> Option<RefLine> {
    use std::io::Read;
    let mut file = std::fs::File::open(path).ok()?;
    let read = file.read(scratch).ok()?;
    let text = String::from_utf8_lossy(&scratch[..read]);
    let Some(rest) = text.strip_prefix("ref:") else { return Some(RefLine { leaves: false, next: None }) };
    let named = rest.trim_start_matches([' ', '\t', '\r', '\n']);
    let target = named.trim_end_matches([' ', '\t', '\r', '\n']).split('\0').next().unwrap_or_default();
    let invalid = target == "refs/heads/.invalid";
    Some(RefLine {
        leaves: read == scratch.len() || (!invalid && !readable_ref(named)),
        next: (readable_ref(target) || invalid).then(|| target.to_string()),
    })
}

fn new_entries(found: Vec<Found>, first: &FirstLook) -> Vec<Found> {
    let mut kept_ref_links = 0;
    found
        .into_iter()
        .filter(|entry| {
            let path = entry.path();
            if !entry.ref_file && !entry.git_process && first.links.get(&path).is_some_and(|bytes| bytes.is_none() || entry.bytes.is_none() || *bytes == entry.bytes) {
                return false;
            }
            if set_aside_name(&entry.name) || DENIED.iter().any(|denied| path == Path::new(denied)) {
                return false;
            }
            let parts: Vec<String> = path.iter().map(|part| part.to_string_lossy().into_owned()).collect();
            let rest: &[String] = if parts.first().is_some_and(|part| part == "worktrees") { parts.get(2..).unwrap_or(&[]) } else { &parts };
            let top = rest.first().map(String::as_str).unwrap_or("");
            let text = entry.text.as_deref();
            let symbolic_ref = (top == "HEAD" || top == "NOTES_MERGE_REF" || (top == "modules" && entry.name == "HEAD") || (top == "refs" && entry.name != "refs"))
                && text.is_some_and(|text| readable_ref(text) && text.len() < REF_READ);
            let annex = entry.name == "annex" && entry.folder.parent().and_then(Path::file_name).is_some_and(|parent| parent == "worktrees") && text == Some("../../annex");
            let editor_lock = entry.name.starts_with(".#")
                && text.is_some_and(|text| !text.is_empty() && !text.starts_with(['.', '/', '\\']) && !text.contains(['/', '\\']));
            if (symbolic_ref || annex || editor_lock) && !entry.ref_file {
                kept_ref_links += 1;
                if kept_ref_links <= KEPT_REF_LINKS {
                    return false;
                }
            }
            true
        })
        .collect()
}

fn set_aside(git_dir: &Path, entries: &[Found]) -> (Vec<String>, usize) {
    let mut moved = Vec::new();
    let mut renamed_in: HashMap<&Path, usize> = HashMap::new();
    let mut past_limit = 0;
    for entry in entries {
        let from = git_dir.join(entry.path());
        let still = std::fs::symlink_metadata(&from).is_ok_and(|meta| {
            let kind = meta.file_type();
            kind.is_symlink() || is_fifo(&kind) || (entry.ref_file && kind.is_file())
        });
        if !still {
            continue;
        }
        let renamed_here = renamed_in.entry(entry.folder.as_path()).or_default();
        if entry.git_process && *renamed_here >= RENAME_LIMIT {
            match std::fs::remove_file(&from) {
                Ok(()) => past_limit += 1,
                Err(error) => crate::skills::debug_log_at(
                    "ERROR",
                    &format!("[Sandbox] could not delete {} in {}: {error}", entry.path().display(), git_dir.display()),
                ),
            }
            continue;
        }
        let hex: String = uuid::Uuid::new_v4().simple().to_string().chars().take(12).collect();
        let renamed = format!(".{}{SET_ASIDE}{hex}", entry.name);
        let shown = entry.path().display().to_string();
        match std::fs::rename(&from, from.with_file_name(&renamed)) {
            Ok(()) => {
                *renamed_here += 1;
                moved.push(format!("{shown} is now {renamed}"));
            }
            Err(error) if error.raw_os_error() == Some(libc::ENAMETOOLONG) => {
                if std::fs::remove_file(&from).is_ok() {
                    moved.push(format!("{shown} could not be renamed and was removed"));
                }
            }
            Err(error) => crate::skills::debug_log_at(
                "ERROR",
                &format!("[Sandbox] could not set aside {shown} in {}: {error}", git_dir.display()),
            ),
        }
    }
    (moved, past_limit)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn git_dir() -> PathBuf {
        let base = std::env::temp_dir().join(format!("git-set-aside-{}", uuid::Uuid::new_v4().simple()));
        let git = base.join(".git");
        std::fs::create_dir_all(git.join("refs/heads")).unwrap();
        std::fs::write(git.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        git
    }

    fn look(git: &Path) -> FirstLook {
        first_look(git)
    }

    fn found(git: &Path) -> Vec<Found> {
        search(git, Instant::now() + FOLDER_BUDGET, false, &[]).found
    }

    #[test]
    fn a_planted_link_and_a_leaving_ref_file_are_set_aside_and_the_rest_stays() {
        let git = git_dir();
        std::os::unix::fs::symlink("/etc", git.join("refs/heads/old")).unwrap();
        let first = look(&git);
        std::os::unix::fs::symlink("/tmp/elsewhere", git.join("info")).unwrap();
        std::os::unix::fs::symlink("refs/heads/main", git.join("refs/heads/feature")).unwrap();
        std::fs::write(git.join("refs/heads/main"), "0123456789abcdef0123456789abcdef01234567\n").unwrap();
        std::fs::write(git.join("refs/heads/escape"), "ref: ../../outside\n").unwrap();
        let to_move = new_entries(found(&git), &first);
        let mut names: Vec<String> = to_move.iter().map(|entry| entry.path().display().to_string()).collect();
        names.sort();
        assert_eq!(names, ["info", "refs/heads/escape"]);
        let (moved, deleted) = set_aside(&git, &to_move);
        assert_eq!((moved.len(), deleted), (2, 0), "{moved:?}");
        assert!(moved.iter().any(|line| line.starts_with("info is now .info.claude-sandbox-quarantine-")), "{moved:?}");
        assert!(std::fs::symlink_metadata(git.join("info")).is_err());
        let aside: Vec<String> = std::fs::read_dir(&git).unwrap().flatten().map(|entry| entry.file_name().to_string_lossy().into_owned()).collect();
        assert!(aside.iter().any(|name| set_aside_name(name)), "{aside:?}");
        assert!(new_entries(found(&git), &first).is_empty());
        std::fs::remove_dir_all(git.parent().unwrap()).unwrap();
    }

    #[test]
    fn ref_files_leave_refs_only_through_a_ref_line_git_cannot_read() {
        let git = git_dir();
        let mut scratch = vec![0u8; REF_READ];
        let file = git.join("refs/heads/x");
        for (text, leaves) in [
            ("ref: refs/heads/main\n", false),
            ("0123456789abcdef0123456789abcdef01234567\n", false),
            ("ref: refs/heads/.invalid\n", false),
            ("ref: ../config\n", true),
            ("ref: refs/../../x\n", true),
            ("ref: refs/heads/a:b\n", true),
        ] {
            std::fs::write(&file, text).unwrap();
            assert_eq!(read_ref(&file, &mut scratch).is_some_and(|line| line.leaves), leaves, "{text:?}");
        }
        std::fs::write(&file, format!("ref: refs/heads/{}", "a".repeat(600))).unwrap();
        assert!(read_ref(&file, &mut scratch).is_some_and(|line| line.leaves));
        std::fs::write(&file, "ref: refs/heads/a\0:b\n").unwrap();
        assert_eq!(read_ref(&file, &mut scratch), Some(RefLine { leaves: true, next: Some("refs/heads/a".into()) }));
        assert!(set_aside_name(".info.claude-sandbox-quarantine-0123456789ab"));
        assert!(!set_aside_name(".info.claude-sandbox-quarantine-0123"));
        std::fs::remove_dir_all(git.parent().unwrap()).unwrap();
    }

    #[test]
    fn a_ref_chain_is_followed_to_where_it_leaves_or_runs_too_long() {
        let git = git_dir();
        std::fs::create_dir_all(git.join("refs/x")).unwrap();
        std::fs::write(git.join("refs/heads/main"), "ref: refs/x/a\n").unwrap();
        std::os::unix::fs::symlink("refs/x/b", git.join("refs/x/a")).unwrap();
        std::fs::write(git.join("refs/x/b"), "ref: refs/x/c\n").unwrap();
        std::fs::write(git.join("refs/x/c"), "ref: refs/x/d\n").unwrap();
        std::fs::write(git.join("refs/x/d"), "ref: refs/x/e\n").unwrap();
        let mut not_searched = Vec::new();
        let ends = chain_ends(&git, &[], &mut not_searched);
        assert_eq!(ends.iter().map(|end| end.path()).collect::<Vec<_>>(), [PathBuf::from("refs/x/c")]);
        assert!(ends[0].ref_file);
        std::fs::write(git.join("refs/x/b"), "ref: refs/heads/main\n").unwrap();
        assert!(chain_ends(&git, &[], &mut not_searched).is_empty());
        std::fs::write(git.join("refs/x/b"), "ref: ../../../elsewhere\n").unwrap();
        assert_eq!(chain_ends(&git, &[], &mut not_searched).iter().map(Found::path).collect::<Vec<_>>(), [PathBuf::from("refs/x/b")]);
        assert!(not_searched.is_empty());
        std::fs::remove_dir_all(git.parent().unwrap()).unwrap();
    }

    #[test]
    fn links_at_git_process_names_are_set_aside_and_deleted_past_the_limit() {
        let git = git_dir();
        std::os::unix::fs::symlink("/etc/passwd", git.join("index.stash.42")).unwrap();
        let first = look(&git);
        assert!(git_process_name("FAST_IMPORT_CRASH_7") && !git_process_name("INDEX.STASH.") && !git_process_name("INDEX.STASH.4X"));
        let found = at_git_process_names(&git);
        assert_eq!(found.iter().map(|entry| entry.name.as_str()).collect::<Vec<_>>(), ["index.stash.42"]);
        let to_move = new_entries(found, &first);
        assert_eq!(to_move.len(), 1);
        let mut many: Vec<Found> = (0..RENAME_LIMIT)
            .map(|n| {
                let name = format!("planted{n}");
                std::os::unix::fs::symlink("/etc", git.join(&name)).unwrap();
                Found { folder: PathBuf::new(), name, text: None, bytes: None, ref_file: false, git_process: false }
            })
            .collect();
        many.extend(to_move);
        let (moved, deleted) = set_aside(&git, &many);
        assert_eq!((moved.len(), deleted), (RENAME_LIMIT, 1));
        assert!(std::fs::symlink_metadata(git.join("index.stash.42")).is_err());
        std::fs::remove_dir_all(git.parent().unwrap()).unwrap();
    }

    #[test]
    fn a_worktree_checked_out_inside_the_git_folder_is_left() {
        let git = git_dir();
        let checkout = git.join("inner");
        std::fs::create_dir_all(&checkout).unwrap();
        std::fs::create_dir_all(git.join("worktrees/inner")).unwrap();
        std::fs::write(checkout.join(".git"), format!("gitdir: {}\n", git.join("worktrees/inner").display())).unwrap();
        std::fs::write(git.join("worktrees/inner/gitdir"), format!("{}\n", checkout.join(".git").display())).unwrap();
        let first = look(&git);
        assert_eq!(first.checkouts, [PathBuf::from("inner")]);
        std::os::unix::fs::symlink("/etc", checkout.join("link")).unwrap();
        assert!(new_entries(found_after(&git, &first), &first).iter().all(|entry| !entry.path().starts_with("inner")));
        std::fs::write(git.join("worktrees/inner/gitdir"), "/elsewhere/.git\n").unwrap();
        assert!(!is_checkout(&git, Path::new("inner")));
        std::fs::remove_dir_all(git.parent().unwrap()).unwrap();
    }
}
