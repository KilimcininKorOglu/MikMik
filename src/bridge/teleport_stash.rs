use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::{Output, Stdio};
use std::sync::LazyLock;

const HARDENED: [&str; 4] = ["-c", "core.hooksPath=/dev/null", "-c", "core.fsmonitor="];
const IGNORE_SUBMODULES: &str = "--ignore-submodules=dirty";
const PRIVATE_INDEX: [&str; 4] = ["-c", "core.splitIndex=false", "-c", "diff.autoRefreshIndex=true"];
const STASH_SHOW: &str = "git --no-pager stash show --include-untracked --no-color --no-ext-diff --no-textconv --no-relative --text -p";
const GIT_BASH_NOTE: &str = "in Git Bash on Windows; non-ASCII text shows as M- codes";

pub const TITLE: &str = "Working directory has changes";
pub const STASH_MESSAGE: &str = "Teleport auto-stash";
pub const STASH_FAILED: &str = "Couldn't stash changes";
pub const LIST_FAILED: &str = "Couldn't list changed files";
pub const NOT_CLEAN: &str = "You have uncommitted changes. Commit or stash them before using --teleport.";

fn debug(message: &str) {
    crate::skills::debug_log_at("error", message);
}

fn git_in(cwd: &Path, args: &[&str], env: &[(&str, &OsStr)]) -> Option<Output> {
    let mut command = crate::platform::command("git");
    command.current_dir(cwd).args(HARDENED).args(args).stdin(Stdio::null());
    for (key, value) in env {
        command.env(key, value);
    }
    crate::sandbox::helper_env::launch(&mut command).output().ok()
}

fn stdout_of(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

fn spaced(text: &str) -> String {
    static RUNS: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"[\p{Cc}\p{Cf}\u{2028}\u{2029}]+").expect("static regex"));
    RUNS.replace_all(text, " ").into_owned()
}

fn shown(text: &str, max: usize) -> String {
    crate::tui::truncate_path(&spaced(text), max)
}

fn clipped(text: &str, max: usize) -> String {
    let total = text.encode_utf16().count();
    if total <= max {
        return text.to_string();
    }
    let mut units = 0;
    let kept: String = text
        .chars()
        .take_while(|ch| {
            units += ch.len_utf16();
            units <= max
        })
        .collect();
    format!("{kept}\u{2026} [+{} chars]", total - kept.encode_utf16().count())
}

fn checkout_root(cwd: &Path) -> PathBuf {
    git_in(cwd, &["rev-parse", "--show-toplevel"], &[])
        .filter(|output| output.status.success())
        .map(|output| PathBuf::from(stdout_of(&output)))
        .filter(|root| !root.as_os_str().is_empty())
        .unwrap_or_else(|| cwd.to_path_buf())
}

fn checkout(cwd: &Path) -> Result<PathBuf, String> {
    let root = checkout_root(cwd);
    if std::fs::symlink_metadata(root.join(".git")).is_err() {
        return Err(format!(
            "Could not verify this checkout's git repository: {} has no .git entry that points back to it",
            root.display()
        ));
    }
    Ok(root)
}

pub fn checkout_clean(cwd: &Path) -> bool {
    match git_in(cwd, &["--no-optional-locks", "status", "--porcelain", IGNORE_SUBMODULES, "-uno"], &[]) {
        Some(output) if output.status.success() => output.stdout.iter().all(u8::is_ascii_whitespace),
        _ => git_in(cwd, &["rev-parse", "--show-toplevel"], &[]).is_none_or(|output| !output.status.success()),
    }
}

pub fn validate_print(cwd: &Path) -> Result<(), String> {
    if checkout_clean(cwd) {
        Ok(())
    } else {
        Err(NOT_CLEAN.to_string())
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Changed {
    pub tracked: Vec<String>,
    pub untracked: Vec<String>,
}

impl Changed {
    pub fn all(&self) -> Vec<String> {
        self.tracked.iter().chain(&self.untracked).cloned().collect()
    }
}

pub fn changed_files(cwd: &Path) -> Result<Changed, String> {
    let output = git_in(cwd, &["--no-optional-locks", "status", "--porcelain", IGNORE_SUBMODULES], &[])
        .filter(|output| output.status.success())
        .ok_or_else(|| "git could not list the changed files".to_string())?;
    let mut changed = Changed::default();
    for line in String::from_utf8_lossy(&output.stdout).split('\n').map(|line| line.trim_end_matches('\r')) {
        if line.is_empty() {
            continue;
        }
        let path = line.get(3..).unwrap_or("");
        if line.starts_with("??") {
            changed.untracked.push(path.to_string());
        } else if !path.is_empty() {
            changed.tracked.push(path.to_string());
        }
    }
    Ok(changed)
}

enum Looked {
    Failed { cause: &'static str, errno: Option<String> },
    Looked { replaced: Vec<String>, assume_unchanged_listed: bool },
}

fn stands(root: &Path, path: &str) -> Result<bool, String> {
    let full = root.join(path);
    let denied = match std::fs::read_dir(&full) {
        Ok(mut entries) => {
            if entries.next().is_none() {
                return Ok(false);
            }
            false
        }
        Err(error) if matches!(error.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory) => return Ok(false),
        Err(error) if matches!(crate::plugin_eval::errno_code(&error).as_deref(), Some("EACCES" | "EPERM")) => true,
        Err(error) => return Err(crate::plugin_eval::errno_code(&error).unwrap_or_else(|| "UNKNOWN".to_string())),
    };
    let parts: Vec<&str> = path.split('/').collect();
    let mut last = None;
    for count in 1..=parts.len() {
        match std::fs::symlink_metadata(root.join(parts[..count].join("/"))) {
            Ok(meta) if meta.file_type().is_symlink() => return Ok(false),
            Ok(meta) if count == parts.len() => last = Some(Ok(meta)),
            Err(error) if count == parts.len() => last = Some(Err(error)),
            _ => {}
        }
    }
    if !denied {
        return Ok(true);
    }
    match last {
        Some(Ok(meta)) => Ok(meta.is_dir()),
        Some(Err(error)) => Err(crate::plugin_eval::errno_code(&error).unwrap_or_else(|| "UNKNOWN".to_string())),
        None => Ok(false),
    }
}

fn look_for_folders(root: &Path) -> Looked {
    if std::fs::symlink_metadata(root.join(".git")).is_err() {
        return Looked::Failed { cause: "no_dot_git_seen_at_cwd", errno: None };
    }
    let changed = git_in(root, &["diff-index", "-z", "--diff-filter=DT", IGNORE_SUBMODULES, "HEAD", "--"], &[]);
    let Some(changed) = changed.filter(|output| output.status.success()) else {
        return Looked::Failed { cause: "changed_listing", errno: None };
    };
    let listed = git_in(root, &["ls-files", "-z", "-v", "-s"], &[]);
    let fields: Vec<String> = changed.stdout.split(|byte| *byte == 0).map(|field| String::from_utf8_lossy(field).into_owned()).collect();
    let mut paths: Vec<String> = Vec::new();
    for (index, field) in fields.iter().enumerate() {
        if index % 2 == 1 && !fields[index - 1].starts_with(":160000") {
            paths.push(field.clone());
        }
    }
    let assume_unchanged_listed = listed.as_ref().is_some_and(|output| output.status.success());
    if let Some(listed) = listed.filter(|output| output.status.success()) {
        for record in listed.stdout.split(|byte| *byte == 0) {
            let record = String::from_utf8_lossy(record);
            let Some(rest) = record.strip_prefix("h ") else { continue };
            let Some((stage, path)) = rest.split_once('\t') else { continue };
            let mut parts = stage.split(' ');
            let (Some(mode), Some(object), Some(number), None) = (parts.next(), parts.next(), parts.next(), parts.next()) else { continue };
            let well_formed = mode.len() == 6
                && mode.bytes().all(|byte| byte.is_ascii_digit())
                && mode != "160000"
                && !object.is_empty()
                && object.bytes().all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
                && number.len() == 1
                && number.bytes().all(|byte| byte.is_ascii_digit());
            if well_formed && !path.is_empty() {
                paths.push(path.to_string());
            }
        }
    }
    let mut seen = std::collections::HashSet::new();
    paths.retain(|path| seen.insert(path.clone()));
    let separators: &[char] = if cfg!(windows) { &['\\', '/'] } else { &['/'] };
    if paths.iter().any(|path| path.starts_with('/') || path.split(separators).any(|part| part == "..")) {
        return Looked::Failed { cause: "tracked_path_leaves_checkout", errno: None };
    }
    let mut replaced = Vec::new();
    for path in paths {
        match stands(root, &path) {
            Ok(true) => replaced.push(path),
            Ok(false) => {}
            Err(errno) => return Looked::Failed { cause: "path_read", errno: Some(errno) },
        }
    }
    Looked::Looked { replaced, assume_unchanged_listed }
}

fn folders_refusal(replaced: &[String]) -> String {
    let first = shown(&replaced[0], 100);
    let others = replaced.len() - 1;
    if others == 0 {
        format!("Nothing was stashed: \"{first}\" is now a folder in place of a tracked file or link, and stashing could delete what's in it for good. Commit the change or move the folder somewhere else, then try again.")
    } else {
        let paths = if others == 1 { "path" } else { "paths" };
        format!("Nothing was stashed: \"{first}\" and {others} other {paths} are now folders in place of tracked files or links, and stashing could delete what's in them for good. Commit the change or move the folders somewhere else, then try again.")
    }
}

pub fn stash(cwd: &Path, message: &str) -> Result<bool, String> {
    stash_under(cwd, message, &crate::config::config_dir())
}

fn stash_under(cwd: &Path, message: &str, config_home: &Path) -> Result<bool, String> {
    let root = checkout(cwd)?;
    let looked = look_for_folders(&root);
    match &looked {
        Looked::Failed { cause, errno } => debug(&format!(
            "[teleport] nothing was stashed: could not check for folders in place of tracked files ({cause}{})",
            errno.as_deref().map(|errno| format!(" {errno}")).unwrap_or_default()
        )),
        Looked::Looked { assume_unchanged_listed: false, .. } => {
            debug("[teleport] the files marked assume-unchanged were not checked for folders in their place: git could not list them")
        }
        Looked::Looked { .. } => {}
    }
    let Looked::Looked { replaced, .. } = looked else { return Ok(false) };
    if !replaced.is_empty() {
        return Err(folders_refusal(&replaced));
    }
    let Changed { untracked, .. } = changed_files(&root).map_err(|error| {
        debug(&format!("Error stashing changes: {error}"));
        STASH_FAILED.to_string()
    })?;
    if !crate::flags::on("tengu_toasty_jellyfish") {
        return Ok(push(&root, message, &untracked, None, || Ok(()))? == Pushed::Stashed);
    }
    let Some(repo) = repository(&root) else {
        debug("[teleport] nothing was stashed: the checkout's .git no longer passes repositoryAt's check, or names a different repository from the one the spawns are pinned to");
        return Ok(false);
    };
    #[cfg(windows)]
    return {
        let _ = config_home;
        stash_in_place(&root, &repo, message, &untracked)
    };
    #[cfg(unix)]
    return stash_with_private_index(&root, &repo, message, &untracked, config_home);
}

struct Repo {
    git_dir: PathBuf,
    common_dir: PathBuf,
}

impl Repo {
    fn folder(&self, in_common: bool) -> &Path {
        if in_common { &self.common_dir } else { &self.git_dir }
    }
}

fn repository(root: &Path) -> Option<Repo> {
    let output = git_in(root, &["rev-parse", "--absolute-git-dir", "--git-common-dir"], &[]).filter(|output| output.status.success())?;
    let text = String::from_utf8_lossy(&output.stdout).into_owned();
    let mut lines = text.lines();
    let git_dir = PathBuf::from(lines.next().filter(|line| !line.is_empty())?);
    let common = Path::new(lines.next().filter(|line| !line.is_empty())?);
    let common_dir = if common.is_absolute() {
        common.to_path_buf()
    } else {
        crate::platform::canonicalize(root.join(common)).unwrap_or_else(|_| root.join(common))
    };
    Some(Repo { git_dir, common_dir })
}

#[derive(Clone, Copy)]
#[cfg_attr(not(unix), allow(dead_code))]
struct Folder {
    dev: u64,
    ino: u64,
    mode: u32,
}

fn folder(path: &Path) -> Option<Folder> {
    let meta = std::fs::symlink_metadata(path).ok().filter(|meta| meta.is_dir())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Some(Folder { dev: meta.dev(), ino: meta.ino(), mode: meta.mode() })
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
        Some(Folder { dev: 0, ino: 0, mode: 0 })
    }
}

fn unmoved(path: &Path, seen: Option<Folder>) -> bool {
    seen.zip(folder(path)).is_some_and(|(seen, now)| seen.dev == now.dev && seen.ino == now.ino)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Absent,
    Directory,
    File,
    Other,
}

fn one_name(meta: &std::fs::Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        meta.nlink() == 1
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
        true
    }
}

fn kind_of(path: &Path) -> Kind {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() => Kind::Directory,
        Ok(meta) if meta.is_file() && one_name(&meta) => Kind::File,
        Ok(_) => Kind::Other,
        Err(error) if matches!(error.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory) => Kind::Absent,
        Err(_) => Kind::Other,
    }
}

fn joined(base: &Path, parts: &[&str]) -> PathBuf {
    parts.iter().fold(base.to_path_buf(), |path, part| path.join(part))
}

fn kind_under(base: &Path, parts: &[&str]) -> Kind {
    let Some((last, folders)) = parts.split_last() else { return kind_of(base) };
    let mut path = base.to_path_buf();
    for folder in folders {
        path.push(folder);
        match kind_of(&path) {
            Kind::Directory => {}
            Kind::Absent => return Kind::Absent,
            _ => return Kind::Other,
        }
    }
    kind_of(&path.join(last))
}

fn read_one_name(path: &Path) -> std::io::Result<Option<String>> {
    use std::io::Read;
    #[cfg(windows)]
    {
        if !std::fs::symlink_metadata(path)?.is_file() {
            return Ok(None);
        }
    }
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(crate::platform::O_NOFOLLOW | crate::platform::O_NONBLOCK);
    }
    let file = options.open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() || !one_name(&meta) || meta.len() > 4096 {
        return Ok(None);
    }
    let mut bytes = Vec::new();
    (&file).take(meta.len()).read_to_end(&mut bytes)?;
    if bytes.len() as u64 != meta.len() {
        return Ok(None);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let again = file.metadata()?;
        if again.nlink() != meta.nlink() || (again.ctime(), again.ctime_nsec()) != (meta.ctime(), meta.ctime_nsec()) {
            return Ok(None);
        }
    }
    Ok(Some(String::from_utf8_lossy(&bytes).into_owned()))
}

fn plain_ref(base: &Path, parts: &[&str]) -> bool {
    match read_one_name(&joined(base, parts)) {
        Ok(Some(text)) => !text.starts_with("ref:"),
        Ok(None) => false,
        Err(error) => error.kind() == std::io::ErrorKind::NotFound,
    }
}

const RECORDS: [(bool, &[&str], bool); 6] = [
    (true, &["logs", "refs", "stash"], false),
    (false, &["logs", "HEAD"], false),
    (false, &["logs", "ORIG_HEAD"], false),
    (true, &["packed-refs"], false),
    (true, &["refs", "stash"], true),
    (false, &["ORIG_HEAD"], true),
];
const OBJECT_FOLDERS: usize = 4096;

fn store_name(name: &str) -> bool {
    let lower = name.to_lowercase();
    lower == "info" || lower == "pack" || (lower.len() == 2 && lower.bytes().all(|byte| byte.is_ascii_hexdigit()))
}

struct Planted {
    path: String,
    in_store: bool,
    probe_failed: Option<String>,
}

fn planted(repo: &Repo, with_index: bool) -> Option<Planted> {
    let mut records: Vec<(bool, &[&str], bool)> = RECORDS.to_vec();
    if with_index {
        records.push((false, &["index"], false));
    }
    let at = |path: &Path, in_store: bool| Some(Planted { path: path.to_string_lossy().into_owned(), in_store, probe_failed: None });
    for &(in_common, parts, is_ref) in &records {
        let base = repo.folder(in_common);
        let kind = kind_under(base, parts);
        if kind != Kind::Absent && (kind != Kind::File || is_ref && !plain_ref(base, parts)) {
            return at(&joined(base, parts), false);
        }
    }
    let head = repo.git_dir.join("HEAD");
    let head_or_ref = || Some(Planted { path: format!("{} or the ref it names", head.to_string_lossy()), in_store: false, probe_failed: None });
    let Ok(Some(text)) = read_one_name(&head) else { return head_or_ref() };
    if let Some(target) = text.strip_prefix("ref:").map(|rest| rest.trim_matches(&[' ', '\t', '\r', '\n'][..])) {
        if target != "refs/heads/.invalid" {
            let parts: Vec<&str> = target.split('/').collect();
            if target.chars().any(|ch| ch <= '\u{1f}' || ch == '\u{7f}' || ch == '\u{fffd}')
                || parts[0] != "refs"
                || parts.iter().any(|part| part.is_empty() || *part == "." || *part == "..")
            {
                return head_or_ref();
            }
            let base = repo.folder(!(parts.len() > 2 && ["bisect", "worktree", "rewritten"].contains(&parts[1])));
            let kind = kind_under(base, &parts);
            if kind != Kind::Absent && !(kind == Kind::File && plain_ref(base, &parts)) {
                return head_or_ref();
            }
        }
    }
    let mut folders = vec![repo.common_dir.as_path()];
    if repo.git_dir != repo.common_dir {
        folders.push(&repo.git_dir);
    }
    for folder in folders {
        let kind = kind_of(&folder.join("reftable"));
        if kind != Kind::Absent && kind != Kind::Directory {
            return at(&folder.join("reftable"), true);
        }
    }
    let objects = repo.common_dir.join("objects");
    let plain = std::fs::symlink_metadata(&objects).is_ok_and(|meta| meta.is_dir());
    let entries: Option<Vec<std::fs::DirEntry>> = std::fs::read_dir(&objects).ok().map(|entries| entries.flatten().collect());
    let Some(entries) = entries.filter(|entries| plain && entries.len() <= OBJECT_FOLDERS) else { return at(&objects, true) };
    for entry in &entries {
        let name = entry.file_name().to_string_lossy().into_owned();
        let kind = match entry.file_type() {
            Ok(kind) if kind.is_dir() => Kind::Directory,
            Ok(kind) if kind.is_file() => Kind::File,
            _ => kind_of(&entry.path()),
        };
        let store = store_name(&name);
        if name.contains('\u{fffd}') || kind == Kind::Other || kind == Kind::File && store {
            let path = if store { entry.path().to_string_lossy().into_owned() } else { format!("{} (its entry \"{}\")", objects.to_string_lossy(), clipped(&name, 40)) };
            return Some(Planted { path, in_store: true, probe_failed: None });
        }
    }
    let alternates = kind_under(&objects, &["info", "alternates"]);
    if alternates != Kind::Absent && alternates != Kind::File {
        return at(&joined(&objects, &["info", "alternates"]), true);
    }
    if !with_index {
        return None;
    }
    let tables = [repo.common_dir.join("reftable"), repo.git_dir.join("reftable")];
    let mut looked = vec![repo.git_dir.clone(), repo.common_dir.clone()];
    for &(in_common, parts, _) in &records {
        looked.extend((1..parts.len()).map(|count| joined(repo.folder(in_common), &parts[..count])));
    }
    looked.push(joined(&repo.common_dir, &["refs", "heads"]));
    looked.extend(tables.iter().cloned());
    looked.push(objects.clone());
    looked.extend(entries.iter().map(std::fs::DirEntry::path));
    let mut seen = std::collections::HashSet::new();
    for path in looked {
        if !seen.insert(path.clone()) {
            continue;
        }
        let probe_failed = match std::fs::read_link(&path) {
            Ok(_) => None,
            Err(error) if !cfg!(windows) || error.kind() == std::io::ErrorKind::NotFound || not_a_link(&error) => continue,
            Err(error) => Some(crate::plugin_eval::errno_code(&error).unwrap_or_else(|| "with no error code".to_string())),
        };
        let entry = (path.parent() == Some(objects.as_path())).then(|| path.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default());
        let named = match entry {
            Some(name) if !store_name(&name) => format!("{} (its entry \"{}\")", objects.to_string_lossy(), clipped(&name, 40)),
            _ => path.to_string_lossy().into_owned(),
        };
        return Some(Planted { path: named, in_store: path.starts_with(&objects) || tables.contains(&path), probe_failed });
    }
    None
}

fn not_a_link(error: &std::io::Error) -> bool {
    error.kind() == std::io::ErrorKind::InvalidInput || cfg!(windows) && error.raw_os_error() == Some(4390)
}

fn planted_refusal(repo: &Repo, planted: &Planted) -> String {
    let shown = shown(&planted.path, 200);
    if let Some(code) = &planted.probe_failed {
        format!("Nothing was stashed: {shown} could not be checked for a junction (readlink answered {code}), so /teleport cannot tell whether git's writes would stay in this checkout. On a network share or a WSL mount this check cannot pass; there, or if the folder is yours and plain, stash or commit your changes yourself, then run /teleport again.")
    } else if planted.path == repo.git_dir.join("index").to_string_lossy() {
        format!("Nothing was stashed: {shown} is a link, has a second name, is not a plain file, or could not be looked at, so git could write what it stages through it. For a link, delete it and run `git reset` in this checkout to rebuild the index from your last commit (your files stay as they are; anything you had staged is unstaged); for a second name, copy the index to a new name in the same folder and move the copy back over it, which keeps what you have staged. Then run /teleport again.")
    } else if planted.in_store {
        format!("Nothing was stashed: {shown} is a link, could not be read, is not the plain folder or file git keeps there, or holds a name or a number of entries git would not make, so git could write the stash's new objects or refs somewhere else. If you did not set this up: do not just delete a link at the object store, one of its folders or the ref table, since what it leads to may be your repository's own objects or refs; move them back into a plain folder at that name (for the alternates file, a plain file). If the store is shared like this on purpose, stash or commit your changes yourself. Then run /teleport again.")
    } else {
        format!("Nothing was stashed: {shown} (or a folder on the way to it) is a link, has a second name, names another ref, cannot be read, or is not a plain file, so git could write the stash's records somewhere else. If you did not set this up: delete the link, or the file that reads \"ref: \u{2026}\" (the file a link leads to is not touched), but never delete HEAD itself, which git needs and which normally reads \"ref: \u{2026}\"; for a file with a second name, copy it to a new name in the same folder and move the copy back over it, which keeps its contents. Do not delete a plain file there: it may hold your branches or your stash list. If the setup is intended (git-new-workdir links these names), stash or commit your changes yourself. Then run /teleport again.")
    }
}

fn check_repository(root: &Path, repo: &Repo, seen: Option<Folder>, with_index: bool) -> Result<(), String> {
    if !unmoved(&repo.git_dir, seen) {
        return Err(git_dir_moved(&repo.git_dir));
    }
    match planted(repo, with_index) {
        Some(planted) => Err(planted_refusal(repo, &planted)),
        None => check_merge_autostash(root, &repo.git_dir),
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Pushed {
    Stashed,
    AddFailed,
    StashFailed,
}

fn push(root: &Path, message: &str, untracked: &[String], index: Option<&Path>, between: impl FnOnce() -> Result<(), String>) -> Result<Pushed, String> {
    let settings: &[&str] = if index.is_some() { &PRIVATE_INDEX } else { &[] };
    let env: Vec<(&str, &OsStr)> = index.map(|index| ("GIT_INDEX_FILE", index.as_os_str())).into_iter().collect();
    if !untracked.is_empty() {
        let mut args: Vec<&str> = settings.to_vec();
        args.extend(["add", "--"]);
        args.extend(untracked.iter().map(String::as_str));
        if !git_in(root, &args, &env).is_some_and(|output| output.status.success()) {
            return Ok(Pushed::AddFailed);
        }
    }
    between()?;
    let mut args: Vec<&str> = settings.to_vec();
    args.extend(["stash", "push", "--message", message]);
    Ok(if git_in(root, &args, &env).is_some_and(|output| output.status.success()) { Pushed::Stashed } else { Pushed::StashFailed })
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct StashList {
    tip: Option<String>,
    count: Option<u64>,
    newest: Option<String>,
}

fn stash_list(root: &Path) -> StashList {
    let tip = git_in(root, &["rev-parse", "--verify", "--quiet", "refs/stash"], &[]).and_then(|output| match output.status.code() {
        Some(1) => Some(String::new()),
        Some(0) => Some(stdout_of(&output)),
        _ => None,
    });
    let count = match tip.as_deref() {
        Some("") => Some(0),
        _ => git_in(root, &["rev-list", "--walk-reflogs", "--count", "refs/stash", "--"], &[])
            .filter(|output| output.status.success())
            .and_then(|output| stdout_of(&output).parse().ok()),
    };
    let newest = match tip.as_deref() {
        Some("") => Some(String::new()),
        _ => git_in(root, &["-c", "log.showSignature=false", "log", "--walk-reflogs", "--max-count=1", "--format=%H %gs", "refs/stash", "--"], &[])
            .filter(|output| output.status.success())
            .map(|output| stdout_of(&output)),
    };
    StashList { tip, count, newest }
}

fn stash_before(root: &Path) -> Result<Option<StashList>, String> {
    if !crate::flags::on("tengu_stateless_raven") {
        return Ok(None);
    }
    let list = stash_list(root);
    if let (Some(tip), Some(count), Some(_)) = (&list.tip, list.count, &list.newest) {
        if tip.is_empty() || count > 0 {
            return Ok(Some(list));
        }
        return Err(format!(
            "Nothing was stashed: refs/stash is set, but git lists no stash entries, so /teleport could not check what a stash adds. A sandboxed command may have caused this, so do not run `git stash pop` yet. Run `{STASH_SHOW} | cat -v` ({GIT_BASH_NOTE}). If it shows changes you did not make, run `git stash drop` and look again. If it says refs/stash@{{0}} is not a valid reference, run `git update-ref -d refs/stash`; `git fsck --lost-found` then lists that commit as dangling. If it prints any other error, or shows only your own changes, run `git stash --include-untracked`, which clears this. Then run /teleport again."
        ));
    }
    Err("Nothing was stashed: git could not read this checkout's refs/stash or its entries, so /teleport could not check what the stash adds. Run /teleport again. If this comes back, fix any error `git stash list` prints, or stash or commit your changes yourself, then run /teleport again.".to_string())
}

fn check_stash_after(root: &Path, repo: &Repo, with_index: bool, before: Option<&StashList>, message: &str, push_failed: bool, index_repair: Option<&str>) -> Result<(), String> {
    let Some(before) = before else { return Ok(()) };
    let planted = planted(repo, with_index);
    let after = if planted.is_none() { stash_list(root) } else { StashList { tip: None, count: None, newest: None } };
    if after == *before {
        return Ok(());
    }
    if let (Some(tip), Some(count), Some(newest)) = (&after.tip, after.count, &after.newest) {
        let subject = newest.strip_prefix(&format!("{tip} ")).unwrap_or("");
        if Some(count) == before.count.map(|count| count + 1)
            && newest.starts_with(&format!("{tip} "))
            && subject.starts_with("On ")
            && subject.ends_with(&format!(": {message}"))
            && !subject.contains('\t')
        {
            return Ok(());
        }
    }
    let before_any = planted.map(|planted| format!(
        "Before any git stash command: {} (or a folder on the way to it) is a link, names another ref, cannot be read, or is not a plain file, and git would read and write through it. If you did not set this up, remove the link, or a stash file that reads \"ref: \u{2026}\" (the file a link leads to is not touched). Never delete HEAD itself, and at the object store or the ref table first move what a link leads to back into a plain folder at that name, since it may be your repository's own objects or refs. ",
        shown(&planted.path, 200)
    )).unwrap_or_default();
    let foreign = format!(
        "the stash list holds something /teleport did not put there, or could not be read, so /teleport stopped. {before_any}Do not run `git stash pop` yet: a sandboxed command may have planted an entry through a MERGE_AUTOSTASH record, and `git stash list` can hide that entry or show it under this stash's name. Run `{STASH_SHOW} | cat -v` ({GIT_BASH_NOTE}), which shows the changes pop would make. If they are the changes you just made, pop. If they are an older stash of yours, or git finds no stash, leave it: this stash's entry is gone. If they are anything else, run `git stash drop`, which drops that entry, and run that `git stash show` again."
    );
    let each = format!("Run `{STASH_SHOW} <commit id> | cat -v` on each, and `git stash apply <commit id>` only on yours.");
    let gone = format!("If this stash's entry is gone, do not pop: `git fsck --lost-found` lists your stash as a dangling commit, beside any planted one. {each}");
    Err(if push_failed {
        format!("The stash did not finish, and {foreign} If this stash's entry is gone, do not pop: your changes are still in your working tree, or `git fsck --lost-found` lists them as a dangling commit, beside any planted one. {each} Then run /teleport again.")
    } else if let Some(repair) = index_repair {
        format!("Your changes were stashed, but {repair}. Do that before anything else. Also, {foreign} {gone} Then run /teleport again.")
    } else {
        format!("Your changes were stashed, but {foreign} {gone} Then run /teleport again.")
    })
}

fn check_merge_autostash(root: &Path, git_dir: &Path) -> Result<(), String> {
    if !crate::flags::on("tengu_stateless_raven") {
        return Ok(());
    }
    let record = git_dir.join("MERGE_AUTOSTASH");
    let absent = kind_of(&record) == Kind::Absent;
    let code = git_in(root, &["rev-parse", "--verify", "--quiet", "MERGE_AUTOSTASH"], &[]).and_then(|output| output.status.code());
    if absent && code == Some(1) {
        return Ok(());
    }
    if absent && code != Some(0) {
        return Err("Nothing was stashed: git could not say whether this checkout has a MERGE_AUTOSTASH record, which a stash would add to your stash list. Run `git rev-parse --verify MERGE_AUTOSTASH`: \"Needed a single revision\" means there is no record; fix any other error it prints. Then run /teleport again.".to_string());
    }
    Err(format!(
        "Nothing was stashed: this checkout has a MERGE_AUTOSTASH record. A stash would add the commit it names to your stash list, where `git stash pop` would apply it. If you started a merge that set your changes aside, finish or abort that merge. If you did not, a sandboxed command may have planted the record: delete {} if it exists, then run `git update-ref -d --no-deref MERGE_AUTOSTASH`. Neither applies anything. A branch or tag of that name causes this too: rename it. Then run /teleport again.",
        shown(&record.to_string_lossy(), 200)
    ))
}

fn git_dir_moved(git_dir: &Path) -> String {
    format!(
        "Nothing was stashed: {} is no longer the plain folder it was when /teleport looked at this checkout (a link or another folder stands there now, or it could not be looked at), so git's writes could land in another repository. If you did not do this, look at what .git is now before running git here again; if you moved it yourself, run /teleport again.",
        shown(&git_dir.to_string_lossy(), 200)
    )
}

#[cfg(windows)]
fn stash_in_place(root: &Path, repo: &Repo, message: &str, untracked: &[String]) -> Result<bool, String> {
    let seen = folder(&repo.git_dir);
    check_repository(root, repo, seen, true)?;
    let before = stash_before(root)?;
    let pushed = push(root, message, untracked, None, || check_repository(root, repo, seen, true))?;
    if pushed == Pushed::AddFailed {
        return Ok(false);
    }
    check_stash_after(root, repo, true, before.as_ref(), message, pushed == Pushed::StashFailed, None)?;
    Ok(pushed == Pushed::Stashed)
}

#[cfg(unix)]
const INDEX_CAP: u64 = 2_147_483_648;

#[cfg(unix)]
fn placement_refusal(failed: crate::cloud_seed::admin::Placement) -> String {
    use crate::cloud_seed::admin::Placement;
    let (why, here) = match failed {
        Placement::Placement(detail) => (detail, true),
        Placement::Home { home, detail, errno } => (errno.map_or(detail, |errno| format!("{}: {errno}", home.display())), true),
        Placement::Other { errno, .. } => (errno.unwrap_or("an unexpected error").to_string(), false),
    };
    let why = clipped(&spaced(&why), 300);
    if here {
        format!("Nothing was stashed: the stash works on a private copy of the index kept under Claude Code's configuration folder, and that folder cannot be used for it here ({why}), so /teleport cannot stash in this setup. Stash or commit your changes yourself (check first that .git/index is a plain file, not a link), then run /teleport again.")
    } else {
        format!("Nothing was stashed: this checkout's index could not be copied to a private place ({why}). Stash or commit your changes yourself (check first that .git/index is a plain file, not a link), then run /teleport again.")
    }
}

#[cfg(unix)]
fn copy_index(index: &Path, to: &Path) -> Result<(), String> {
    let mut left = INDEX_CAP as i128;
    let (why, cause) = match crate::cloud_seed::admin::copy_plain(index, to, &mut left, &index.to_string_lossy(), "index", INDEX_CAP) {
        Ok(Ok(())) => return Ok(()),
        Ok(Err(refusal)) => (refusal.why, refusal.cause),
        Err(error) => (crate::plugin_eval::errno_code(&error).unwrap_or_else(|| "an unexpected error".to_string()), "other".to_string()),
    };
    let why = clipped(&spaced(&why), 300);
    Err(match cause.as_str() {
        "index_link" => format!("Nothing was stashed: this checkout's .git/index is a link ({why}), and git would write to the file it leads to. Delete the link, run `git reset` in this checkout to rebuild the index from your last commit (your files stay as they are; anything you had staged is unstaged), then run /teleport again."),
        "index_second_name" => format!("Nothing was stashed: {why}: the same file also stands under another name, possibly somewhere a sandboxed command can write. Give the index a file of its own, which keeps what you have staged: in the folder that holds it run `rm -f index.new && cp index index.new && mv index.new index`, then run /teleport again."),
        _ => format!("Nothing was stashed: this checkout's index could not be copied to a private place ({why}). Stash or commit your changes yourself (check first that .git/index is a plain file, not a link), then run /teleport again."),
    })
}

#[cfg(unix)]
fn stash_with_private_index(root: &Path, repo: &Repo, message: &str, untracked: &[String], config_home: &Path) -> Result<bool, String> {
    use std::os::unix::fs::OpenOptionsExt;
    let seen = folder(&repo.git_dir);
    if seen.is_none() {
        return Err(git_dir_moved(&repo.git_dir));
    }
    let index = repo.git_dir.join("index");
    let lock_path = repo.git_dir.join("index.lock");
    let lock = match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .custom_flags(crate::platform::O_NOFOLLOW | crate::platform::O_NONBLOCK)
        .open(&lock_path)
    {
        Ok(lock) => lock,
        Err(error) => {
            let code = crate::plugin_eval::errno_code(&error);
            let shown_lock = shown(&lock_path.to_string_lossy(), 200);
            return Err(if code.as_deref() == Some("EEXIST") {
                format!("Nothing was stashed: {shown_lock} exists, so another git process may be writing this checkout's index. If no other git is running, delete that file and run /teleport again.")
            } else {
                format!(
                    "Nothing was stashed: this checkout's index could not be locked ({shown_lock}{}). Check that you can write to this checkout's .git folder, then run /teleport again.",
                    code.map(|code| format!(": {code}")).unwrap_or_default()
                )
            });
        }
    };
    let hold = Registered::new(Hold { lock_path: lock_path.clone(), git_dir: repo.git_dir.clone(), seen, held: std::sync::atomic::AtomicBool::new(true) });
    let mut private = None;
    let result = (|| -> Result<bool, String> {
        let common = repo.common_dir.as_path();
        let enclosing = if common.file_name().is_some_and(|name| name == ".git") { common.parent().unwrap_or(common) } else { common };
        let (dir, _) = crate::cloud_seed::admin::private_dir(config_home, root, &repo.git_dir, enclosing).map_err(placement_refusal)?;
        let own_index = dir.join("index");
        private = Some(dir);
        copy_index(&index, &own_index)?;
        check_repository(root, repo, seen, false)?;
        let before = stash_before(root)?;
        let pushed = push(root, message, untracked, Some(&own_index), || check_repository(root, repo, seen, false))?;
        match pushed {
            Pushed::AddFailed => return Ok(false),
            Pushed::StashFailed => {
                check_stash_after(root, repo, false, before.as_ref(), message, true, None)?;
                return Err(format!(
                    "The stash did not finish, so /teleport stopped. Your changes are in the newest stash entry if git stored one before it failed, and otherwise still in your working tree. Run `{STASH_SHOW} | cat -v` ({GIT_BASH_NOTE}), which shows the changes pop would make, and pop only if they are the changes you just made. Then run /teleport again."
                ));
            }
            Pushed::Stashed => {}
        }
        if let Err(failed) = install_index(&lock, &own_index, &lock_path, &index, repo, seen, &hold.0.held) {
            debug(&format!("[teleport] the stash was made but the index was not installed ({}: {})", failed.step, failed.code.as_deref().unwrap_or("no errno code")));
            let why = failed.code.or_else(|| failed.why.map(str::to_string)).unwrap_or_else(|| format!("the {} failed", failed.step));
            let repair = format!(
                "this checkout's index could not be updated to match ({why}), so `git status` will show changes that are not there. First check that .git/index is a plain file: if it is a link, delete it, because git would write to the file it leads to. Then run `git reset` in this checkout (if that fails, check that .git/index is not a folder and that you can write to the .git folder; if git says index.lock exists and no other git is running, delete that file first)"
            );
            check_stash_after(root, repo, false, before.as_ref(), message, false, Some(&repair))?;
            return Err(format!("Your changes were stashed (`git stash list` shows them), but {repair} and run /teleport again; your changes stay in the stash."));
        }
        check_stash_after(root, repo, false, before.as_ref(), message, false, None)?;
        Ok(true)
    })();
    drop(lock);
    hold.0.release();
    drop(hold);
    if let Some(dir) = private {
        let _ = std::fs::remove_dir_all(dir);
    }
    result
}

#[cfg(unix)]
struct Hold {
    lock_path: PathBuf,
    git_dir: PathBuf,
    seen: Option<Folder>,
    held: std::sync::atomic::AtomicBool,
}

#[cfg(unix)]
impl Hold {
    fn release(&self) {
        if unmoved(&self.git_dir, self.seen) && self.held.swap(false, std::sync::atomic::Ordering::SeqCst) {
            let _ = std::fs::remove_file(&self.lock_path);
        }
    }
}

#[cfg(unix)]
static HOLDS: std::sync::Mutex<Vec<std::sync::Arc<Hold>>> = std::sync::Mutex::new(Vec::new());

#[cfg(unix)]
extern "C" fn release_at_exit() {
    let holds = std::mem::take(&mut *HOLDS.lock().unwrap_or_else(|poison| poison.into_inner()));
    for hold in holds {
        hold.release();
    }
}

#[cfg(unix)]
struct Registered(std::sync::Arc<Hold>);

#[cfg(unix)]
impl Registered {
    fn new(hold: Hold) -> Registered {
        static AT_EXIT: std::sync::Once = std::sync::Once::new();
        // SAFETY: `release_at_exit` is an `extern "C"` function with no arguments.
        AT_EXIT.call_once(|| unsafe {
            libc::atexit(release_at_exit);
        });
        let hold = std::sync::Arc::new(hold);
        HOLDS.lock().unwrap_or_else(|poison| poison.into_inner()).push(hold.clone());
        Registered(hold)
    }
}

#[cfg(unix)]
impl Drop for Registered {
    fn drop(&mut self) {
        HOLDS.lock().unwrap_or_else(|poison| poison.into_inner()).retain(|hold| !std::sync::Arc::ptr_eq(hold, &self.0));
    }
}

#[cfg(unix)]
const EXITING: &str = "Claude Code was exiting and had already released its lock on the index";

#[cfg(unix)]
struct NotInstalled {
    step: &'static str,
    code: Option<String>,
    why: Option<&'static str>,
}

#[cfg(unix)]
impl NotInstalled {
    fn io(step: &'static str) -> impl Fn(std::io::Error) -> NotInstalled {
        move |error| NotInstalled { step, code: crate::plugin_eval::errno_code(&error), why: None }
    }

    fn stopped(step: &'static str, why: &'static str) -> NotInstalled {
        NotInstalled { step, code: None, why: Some(why) }
    }
}

#[cfg(unix)]
fn copy_exact(to: &std::fs::File, from: &std::fs::File, size: u64, step: &'static str) -> Result<(), NotInstalled> {
    use std::os::unix::fs::FileExt;
    let mut buffer = vec![0u8; 1 << 20];
    let mut at = 0u64;
    while at < size {
        let want = buffer.len().min((size - at) as usize);
        let read = from.read_at(&mut buffer[..want], at).map_err(NotInstalled::io(step))?;
        if read == 0 {
            return Err(NotInstalled::stopped(step, "the stash's copy of the index was shorter than expected"));
        }
        if to.write_at(&buffer[..read], at).map_err(NotInstalled::io(step))? != read {
            return Err(NotInstalled::stopped(step, "a write of the index fell short"));
        }
        at += read as u64;
    }
    Ok(())
}

#[cfg(unix)]
fn install_index(lock: &std::fs::File, own_index: &Path, lock_path: &Path, index: &Path, repo: &Repo, seen: Option<Folder>, held: &std::sync::atomic::AtomicBool) -> Result<(), NotInstalled> {
    use std::sync::atomic::Ordering::SeqCst;
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
    const OPEN: &str = "read of the private index";
    const COPY: &str = "copy into index.lock";
    const RECHECK: &str = "check of index.lock before the rename";
    const RENAME: &str = "rename onto .git/index";
    const REWRITE: &str = "rewrite of .git/index in place";
    let flags = crate::platform::O_NOFOLLOW | crate::platform::O_NONBLOCK;
    if !held.load(SeqCst) {
        return Err(NotInstalled::stopped(OPEN, EXITING));
    }
    let source = std::fs::OpenOptions::new().read(true).custom_flags(flags).open(own_index).map_err(NotInstalled::io(OPEN))?;
    if let (Ok(meta), Some(seen)) = (std::fs::symlink_metadata(index), seen) {
        if meta.is_file() {
            let _ = lock.set_permissions(std::fs::Permissions::from_mode(0o600 | meta.mode() & seen.mode & 0o066));
        }
    }
    let copied = source.metadata().map_err(NotInstalled::io(COPY))?;
    copy_exact(lock, &source, copied.len(), COPY)?;
    let now = std::time::SystemTime::now();
    let modified = copied
        .modified()
        .ok()
        .filter(|time| time.duration_since(std::time::UNIX_EPOCH).is_ok_and(|age| age.as_millis() >= 1000) && *time <= now)
        .unwrap_or(now);
    let times = std::fs::FileTimes::new().set_accessed(modified).set_modified(modified);
    let _ = lock.set_times(times);
    if !held.load(SeqCst) {
        return Err(NotInstalled::stopped(COPY, EXITING));
    }
    let ours = lock.metadata().map_err(NotInstalled::io(RECHECK))?;
    let at_path = std::fs::symlink_metadata(lock_path).ok();
    if at_path.is_none_or(|at| at.ino() != ours.ino() || at.dev() != ours.dev()) || ours.nlink() != 1 || !unmoved(&repo.git_dir, seen) {
        held.store(false, SeqCst);
        return Err(NotInstalled::stopped(RECHECK, "index.lock or the .git folder was exchanged, or the lock removed or given a second name, while the stash ran"));
    }
    match std::fs::rename(lock_path, index) {
        Ok(()) => {
            held.store(false, SeqCst);
            return Ok(());
        }
        Err(error) if !matches!(crate::plugin_eval::errno_code(&error).as_deref(), Some("EXDEV" | "EPERM" | "EEXIST" | "EBUSY")) => {
            return Err(NotInstalled::io(RENAME)(error));
        }
        Err(_) => {}
    }
    if !held.load(SeqCst) {
        return Err(NotInstalled::stopped(RENAME, EXITING));
    }
    if !unmoved(&repo.git_dir, seen) {
        held.store(false, SeqCst);
        return Err(NotInstalled::stopped(RENAME, "the .git folder was exchanged while the stash ran"));
    }
    let target = std::fs::OpenOptions::new().write(true).custom_flags(flags).open(index).map_err(NotInstalled::io(REWRITE))?;
    let meta = target.metadata().map_err(NotInstalled::io(REWRITE))?;
    if !meta.is_file() || meta.nlink() != 1 {
        return Err(NotInstalled::stopped(REWRITE, ".git/index is not a plain file with one name"));
    }
    target.set_len(0).map_err(NotInstalled::io(REWRITE))?;
    copy_exact(&target, &source, copied.len(), REWRITE)?;
    let _ = target.set_times(times);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn git(dir: &Path, args: &[&str]) -> String {
        let output = std::process::Command::new("git")
            .current_dir(dir)
            .args(["-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false"])
            .args(args)
            .output()
            .expect("git runs");
        assert!(output.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&output.stderr));
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    }

    fn repo() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("claude-teleport-stash-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        git(&dir, &["init", "-q"]);
        git(&dir, &["config", "core.autocrlf", "false"]);
        std::fs::write(dir.join("tracked.txt"), "one\n").unwrap();
        std::fs::create_dir_all(dir.join("gone")).unwrap();
        std::fs::write(dir.join("gone/file"), "x\n").unwrap();
        git(&dir, &["add", "."]);
        git(&dir, &["commit", "-q", "-m", "base"]);
        dir
    }

    fn config_for(dir: &Path) -> PathBuf {
        let config = PathBuf::from(format!("{}-config", dir.display()));
        std::fs::create_dir_all(&config).unwrap();
        config
    }

    fn remove(dir: &Path) {
        let _ = std::fs::remove_dir_all(dir);
        let _ = std::fs::remove_dir_all(format!("{}-config", dir.display()));
    }

    #[test]
    fn a_checkout_with_changes_is_stashed_with_its_untracked_files_and_left_clean() {
        let dir = repo();
        let config = config_for(&dir);
        assert!(checkout_clean(&dir));
        assert_eq!(validate_print(&dir), Ok(()));
        std::fs::write(dir.join("new.txt"), "new\n").unwrap();
        assert!(checkout_clean(&dir));
        std::fs::write(dir.join("tracked.txt"), "two\n").unwrap();
        assert!(!checkout_clean(&dir));
        assert_eq!(validate_print(&dir), Err(NOT_CLEAN.to_string()));
        let changed = changed_files(&dir).unwrap();
        assert_eq!(changed, Changed { tracked: vec!["tracked.txt".into()], untracked: vec!["new.txt".into()] });
        assert_eq!(changed.all(), vec!["tracked.txt".to_string(), "new.txt".to_string()]);

        assert_eq!(stash_under(&dir.join("gone"), STASH_MESSAGE, &config), Ok(true));
        assert!(checkout_clean(&dir));
        assert!(!dir.join("new.txt").exists());
        assert!(!dir.join(".git/index.lock").exists());
        assert_eq!(git(&dir, &["status", "--porcelain"]), "");
        let list = git(&dir, &["stash", "list", "--format=%gs"]);
        assert!(list.ends_with(": Teleport auto-stash"), "{list}");
        git(&dir, &["stash", "pop", "-q"]);
        assert_eq!(std::fs::read_to_string(dir.join("tracked.txt")).unwrap(), "two\n");
        assert_eq!(std::fs::read_to_string(dir.join("new.txt")).unwrap(), "new\n");
        remove(&dir);
    }

    #[test]
    fn a_folder_in_place_of_a_tracked_file_or_a_held_index_lock_stashes_nothing() {
        let dir = repo();
        let config = config_for(&dir);
        std::fs::write(dir.join("tracked.txt"), "two\n").unwrap();
        std::fs::remove_file(dir.join("gone/file")).unwrap();
        std::fs::create_dir_all(dir.join("gone/file")).unwrap();
        std::fs::write(dir.join("gone/file/keep"), "mine\n").unwrap();
        assert_eq!(
            stash_under(&dir, STASH_MESSAGE, &config),
            Err("Nothing was stashed: \"gone/file\" is now a folder in place of a tracked file or link, and stashing could delete what's in it for good. Commit the change or move the folder somewhere else, then try again.".to_string())
        );
        assert_eq!(git(&dir, &["stash", "list"]), "");
        assert!(dir.join("gone/file/keep").exists());

        std::fs::remove_dir_all(dir.join("gone/file")).unwrap();
        std::fs::write(dir.join(".git/index.lock"), "").unwrap();
        #[cfg(unix)]
        {
            let refused = stash_under(&dir, STASH_MESSAGE, &config).unwrap_err();
            assert!(refused.starts_with("Nothing was stashed: ") && refused.contains("index.lock exists, so another git process may be writing this checkout's index."), "{refused}");
        }
        #[cfg(windows)]
        assert_eq!(stash_under(&dir, STASH_MESSAGE, &config), Ok(false));
        assert!(dir.join(".git/index.lock").exists(), "someone else's lock stays");
        assert_eq!(git(&dir, &["stash", "list"]), "");
        remove(&dir);
    }

    #[test]
    fn a_merge_autostash_record_stops_the_stash() {
        let dir = repo();
        let config = config_for(&dir);
        std::fs::write(dir.join("tracked.txt"), "two\n").unwrap();
        let head = git(&dir, &["rev-parse", "HEAD"]);
        std::fs::write(dir.join(".git/MERGE_AUTOSTASH"), format!("{head}\n")).unwrap();
        let refused = stash_under(&dir, STASH_MESSAGE, &config).unwrap_err();
        assert!(refused.starts_with("Nothing was stashed: this checkout has a MERGE_AUTOSTASH record."), "{refused}");
        assert!(!dir.join(".git/index.lock").exists());
        assert_eq!(git(&dir, &["stash", "list"]), "");
        remove(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn a_link_or_a_stray_entry_where_the_stash_writes_stops_it_before_git_runs() {
        let dir = repo();
        let config = config_for(&dir);
        std::fs::write(dir.join("tracked.txt"), "two\n").unwrap();
        let git_dir = PathBuf::from(git(&dir, &["rev-parse", "--absolute-git-dir"]));
        let records = |path: &str| format!("Nothing was stashed: {path} (or a folder on the way to it) is a link, has a second name, names another ref, cannot be read, or is not a plain file, so git could write the stash's records somewhere else. If you did not set this up: delete the link, or the file that reads \"ref: \u{2026}\" (the file a link leads to is not touched), but never delete HEAD itself, which git needs and which normally reads \"ref: \u{2026}\"; for a file with a second name, copy it to a new name in the same folder and move the copy back over it, which keeps its contents. Do not delete a plain file there: it may hold your branches or your stash list. If the setup is intended (git-new-workdir links these names), stash or commit your changes yourself. Then run /teleport again.");
        let store = |path: &str| format!("Nothing was stashed: {path} is a link, could not be read, is not the plain folder or file git keeps there, or holds a name or a number of entries git would not make, so git could write the stash's new objects or refs somewhere else. If you did not set this up: do not just delete a link at the object store, one of its folders or the ref table, since what it leads to may be your repository's own objects or refs; move them back into a plain folder at that name (for the alternates file, a plain file). If the store is shared like this on purpose, stash or commit your changes yourself. Then run /teleport again.");
        let refused = |expected: String| {
            assert_eq!(stash_under(&dir, STASH_MESSAGE, &config), Err(expected));
            assert!(!git_dir.join("index.lock").exists());
            assert_eq!(git(&dir, &["stash", "list"]), "");
            assert_eq!(std::fs::read_to_string(dir.join("tracked.txt")).unwrap(), "two\n");
        };

        let log = git_dir.join("logs/refs/stash");
        std::fs::create_dir_all(log.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(config.join("stash-log"), &log).unwrap();
        refused(records(&log.display().to_string()));
        assert!(!config.join("stash-log").exists(), "nothing was written through the link");
        std::fs::remove_file(&log).unwrap();

        let branch = git_dir.join(git(&dir, &["symbolic-ref", "HEAD"]));
        let tip = std::fs::read_to_string(&branch).unwrap();
        std::fs::write(config.join("branch"), &tip).unwrap();
        std::fs::remove_file(&branch).unwrap();
        std::os::unix::fs::symlink(config.join("branch"), &branch).unwrap();
        refused(records(&format!("{} or the ref it names", git_dir.join("HEAD").display())));
        std::fs::remove_file(&branch).unwrap();
        std::fs::write(&branch, &tip).unwrap();

        std::fs::write(git_dir.join("reftable"), "").unwrap();
        refused(store(&git_dir.join("reftable").display().to_string()));
        std::fs::remove_file(git_dir.join("reftable")).unwrap();

        let objects = git_dir.join("objects");
        std::os::unix::fs::symlink(&config, objects.join("zz")).unwrap();
        refused(store(&format!("{} (its entry \"zz\")", objects.display())));
        std::fs::remove_file(objects.join("zz")).unwrap();
        let free = (0..=255u8).map(|byte| format!("{byte:02x}")).find(|name| !objects.join(name).exists()).unwrap();
        std::fs::write(objects.join(&free), "").unwrap();
        refused(store(&objects.join(&free).display().to_string()));
        std::fs::remove_file(objects.join(&free)).unwrap();

        assert_eq!(stash_under(&dir, STASH_MESSAGE, &config), Ok(true));
        assert_eq!(git(&dir, &["status", "--porcelain"]), "");
        remove(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn a_private_index_folder_inside_the_checkout_open_to_others_or_a_linked_index_stashes_nothing() {
        use std::os::unix::fs::PermissionsExt;
        let dir = repo();
        std::fs::write(dir.join("tracked.txt"), "two\n").unwrap();
        let here = |why: &str| format!("Nothing was stashed: the stash works on a private copy of the index kept under Claude Code's configuration folder, and that folder cannot be used for it here ({why}), so /teleport cannot stash in this setup. Stash or commit your changes yourself (check first that .git/index is a plain file, not a link), then run /teleport again.");

        let inside = dir.join(".claude-home");
        std::fs::create_dir_all(&inside).unwrap();
        assert_eq!(stash_under(&dir, STASH_MESSAGE, &inside), Err(here("~/.claude/seed-admin lies inside this working tree or its repository")));
        assert!(!inside.join("seed-admin").exists());
        assert!(!dir.join(".git/index.lock").exists());

        let config = config_for(&dir);
        let seed_admin = config.join("seed-admin");
        std::fs::create_dir_all(&seed_admin).unwrap();
        std::fs::set_permissions(&seed_admin, std::fs::Permissions::from_mode(0o777)).unwrap();
        assert_eq!(stash_under(&dir, STASH_MESSAGE, &config), Err(here(&format!("{} is not a plain directory of this user", seed_admin.display()))));
        assert!(!dir.join(".git/index.lock").exists());

        std::fs::set_permissions(&seed_admin, std::fs::Permissions::from_mode(0o700)).unwrap();
        let index = PathBuf::from(git(&dir, &["rev-parse", "--absolute-git-dir"])).join("index");
        std::fs::rename(&index, config.join("index")).unwrap();
        std::os::unix::fs::symlink(config.join("index"), &index).unwrap();
        assert_eq!(
            stash_under(&dir, STASH_MESSAGE, &config),
            Err(format!("Nothing was stashed: this checkout's .git/index is a link ({} is a symbolic link), and git would write to the file it leads to. Delete the link, run `git reset` in this checkout to rebuild the index from your last commit (your files stay as they are; anything you had staged is unstaged), then run /teleport again.", index.display()))
        );
        assert!(std::fs::symlink_metadata(&index).unwrap().file_type().is_symlink());
        assert_eq!(git(&dir, &["stash", "list"]), "");
        assert_eq!(std::fs::read_to_string(dir.join("tracked.txt")).unwrap(), "two\n");
        remove(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn an_exit_mid_stash_removes_the_held_lock_and_the_index_is_left_alone() {
        let dir = repo();
        let repo = repository(&dir).unwrap();
        let git_dir = repo.git_dir.clone();
        let index = git_dir.join("index");
        let before = std::fs::read(&index).unwrap();
        let own_index = PathBuf::from(format!("{}-index", dir.display()));
        std::fs::write(&own_index, "not this index").unwrap();
        let lock_path = git_dir.join("index.lock");
        let lock = std::fs::OpenOptions::new().write(true).create_new(true).open(&lock_path).unwrap();
        let seen = folder(&git_dir);
        let hold = Registered::new(Hold { lock_path: lock_path.clone(), git_dir: git_dir.clone(), seen, held: std::sync::atomic::AtomicBool::new(true) });
        assert!(HOLDS.lock().unwrap().iter().any(|held| std::sync::Arc::ptr_eq(held, &hold.0)));

        hold.0.release();
        assert!(!lock_path.exists());
        let stopped = install_index(&lock, &own_index, &lock_path, &index, &repo, seen, &hold.0.held).err().map(|failed| (failed.step, failed.why));
        assert_eq!(stopped, Some(("read of the private index", Some("Claude Code was exiting and had already released its lock on the index"))));
        assert_eq!(std::fs::read(&index).unwrap(), before);
        assert!(!lock_path.exists());

        std::fs::write(&lock_path, "").unwrap();
        hold.0.release();
        assert!(lock_path.exists());
        drop(hold);
        std::fs::remove_file(&lock_path).unwrap();

        let hold = Registered::new(Hold { lock_path: lock_path.clone(), git_dir: git_dir.clone(), seen, held: std::sync::atomic::AtomicBool::new(true) });
        let moved = PathBuf::from(format!("{}-moved", git_dir.display()));
        std::fs::rename(&git_dir, &moved).unwrap();
        std::fs::create_dir_all(&git_dir).unwrap();
        std::fs::write(&lock_path, "").unwrap();
        hold.0.release();
        assert!(lock_path.exists());
        assert!(hold.0.held.load(std::sync::atomic::Ordering::SeqCst));
        let held = hold.0.clone();
        drop(hold);
        assert!(!HOLDS.lock().unwrap().iter().any(|other| std::sync::Arc::ptr_eq(other, &held)));
        let _ = std::fs::remove_file(&own_index);
        remove(&dir);
    }
}
