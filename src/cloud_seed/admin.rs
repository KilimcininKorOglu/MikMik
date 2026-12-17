use std::fs;
use std::io::{self, Read as _, Write as _};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
#[cfg(not(target_os = "linux"))]
use std::process::Stdio;
use std::time::{Duration, SystemTime};

use super::git;
use super::layout::{self, AttributeSetting, Checked, Entry};
use super::Failure;

const FILE_CAP: u64 = 268_435_456;
const SHARED_INDEX_CAP: usize = 64;
const SHARED_INDEX_TOTAL: u64 = 1_073_741_824;
const SWEEP_AGE: Duration = Duration::from_secs(3600);
const OBJECT_FOLDERS: usize = 4096;
const CARRIED_CORE: [&str; 9] = [
    "core.autocrlf", "core.eol", "core.safecrlf", "core.symlinks", "core.filemode", "core.ignorecase", "core.precomposeunicode", "core.checkstat", "core.trustctime",
];
const PATH_SETTINGS: [&str; 2] = ["core.excludesfile", "core.attributesfile"];

fn debug(message: &str) {
    crate::skills::debug_log_line(message);
}

const FRESH_CLONE: &str = "a fresh clone from the remote (with no remote: a new folder and git init), copy your files over by hand, but not the .git folder, then retry there. Keep this folder: commits that you have not pushed, other branches and stashes exist only here.";
const RESET: &str = "`git reset` then rebuilds the index from HEAD (what was staged becomes unstaged; your files are untouched)";
const NOT_ONE_PLAIN_FILE: &str = "is not one plain file: it is a link, has a second name (a hard link, as tools that merge identical files make), is a folder or a special file, is missing where git needs it, or could not be examined. Git normally writes a plain file with one name there. Check with ls -l: a link shows an arrow (->), and the number after the permissions counts the names. If it is a plain file and that number is above 1, copy the file, move the copy over it (cp, then mv; git reads the copy the same), and retry. If it is anything else, start from a fresh clone of the repository instead (your uncommitted changes stay in this folder); where git itself writes links there (its core.preferSymlinkRefs setting), switch that setting off first.";
pub(super) const GIT_DIR_CHANGED: &str = "Not uploading this working tree: its git directory changed while the upload was being prepared, holds something git itself never puts there, or could not be inspected \u{2014} another git process (a background fetch or gc) may have written packs meanwhile, in which case let it finish and retry; otherwise look for a commondir or objects/info/alternates file, or a link, special or unreadable entry where its branches, tags, HEAD, the temporary refs/seed entries, their logs, or objects go (commondir, refs/heads, refs/tags, refs/seed, logs/refs/seed, logs/HEAD, objects/info, objects/pack) before retrying.";

fn look_at_index() -> String {
    format!("look at the file named index in this checkout\u{2019}s git directory (in an ordinary checkout: ls -l .git/index; a link shows an arrow, ->). If it is a link, do not run git in this folder, since git would write through it to whatever it points at: use {FRESH_CLONE} If it is not a link,")
}

fn advice(cause: &str) -> String {
    let fresh = layout::fresh_clone_advice();
    match cause {
        "index_link" => format!(" Git never makes it a link: if you did not, something else did, and git would write through it. {fresh}"),
        "index_second_name" => format!(" Git never gives it a second name, and through that name something else can change the file under git. Look at it (ls -l). Remove the other name if you can find it (`find . -samefile` with the file named above, run in this directory), or remove that file itself: {RESET}. Then retry."),
        "index_too_large" => " This upload has no way round that limit.".into(),
        "index_other" => format!(" Look at it first (ls -l) and remove it if it is not an index git wrote; {RESET}. Then retry."),
        "shallow_link" => format!(" Git never makes it a link: if you did not, something else did. {fresh}"),
        "shallow_second_name" => " Git never gives it a second name. Look at it (ls -l) and remove the other name if you can find it (`find . -samefile` with the file named above, run in this directory); or copy the file named above to a new name and move the copy over it. Then retry.".into(),
        "shallow_other" => " Look at it (ls -l): git keeps the list of this clone\u{2019}s shallow commits there, as a small plain file \u{2014} if this clone was not made with --depth, nothing should stand there and it can be removed. Then retry.".into(),
        "shared_index" => format!(" Look at the split-index files (sharedindex.*) first (ls -l; a link shows an arrow, ->). If one is a link, git did not make it so, and git reads the index through it: do not run git in this folder, and use {FRESH_CLONE} If none is a link, do not delete any of these files by hand: the index may need one of them, and which one can change whenever git writes the index. Use a fresh clone in this case too, by the same steps."),
        "shared_index_too_large" => format!(" Do not delete that split-index file by hand: the index may need it. If this project has so many files that a fresh clone\u{2019}s index would be over that limit too, this upload has no way round it. If not, use {FRESH_CLONE}"),
        "head" => format!(" First {} check out a branch or a commit (`git switch`), and retry.", look_at_index()),
        "symbolic_head" => format!(" First {} check out a branch by its own name (`git switch`; if it is the one that `git status` already shows, git answers \u{201C}Already on\u{201D}, and your uncommitted work stays), and retry.", look_at_index()),
        "refs" => " `git for-each-ref` shows what git makes of them: rename or repair that branch or tag, then retry.".into(),
        "config" => format!(" First {} check `git status` here, and retry.", look_at_index()),
        "other" => format!(" Retry; if it keeps happening, first {} `git status` here shows whether git itself still reads this checkout.", look_at_index()),
        _ => "undefined".into(),
    }
}

pub(super) fn fault_text(fault: &str) -> String {
    let fresh = layout::fresh_clone_advice();
    match fault {
        "work_tree_replaced" => "Not uploading this working tree: this folder was moved, removed or replaced while the upload was being prepared, or could not be examined. Try again; if it happens again, look for another program that moves or recreates this folder.".into(),
        "git_dir_head_not_plain" => format!("Not uploading this working tree: HEAD in its git directory (usually .git/HEAD) {NOT_ONE_PLAIN_FILE}"),
        "git_dir_packed_refs_not_plain" => format!("Not uploading this working tree: packed-refs in its git directory (usually .git/packed-refs) {NOT_ONE_PLAIN_FILE}"),
        "git_dir_refs_not_plain" => format!("Not uploading this working tree: an entry at or under refs/heads, refs/tags or refs/remotes in its git directory (in an ordinary checkout, find .git/refs -type l -o -type f -links +1 lists such entries) {NOT_ONE_PLAIN_FILE}"),
        "git_dir_objects_not_plain" => format!("Not uploading this working tree: the objects folder in its git directory (usually .git/objects) holds a link, a special file, a file directly in it that has a second name (a hard link), a folder where git keeps only files (in objects/pack or in objects/00 to objects/ff), an entry whose name is not valid UTF-8, more than 4,096 folders directly in it, or something that could not be examined (ls -lR .git/objects shows which). {fresh}"),
        "git_dir_objects_changed" => "Not uploading this working tree: something wrote to objects/pack or objects/info in its git directory (usually .git) while the upload was being prepared. Usually that is another git process, such as a fetch, gc or maintenance run that an editor started. Let it finish, then retry. If it keeps happening with no git running, find out what else writes there.".into(),
        _ => GIT_DIR_CHANGED.into(),
    }
}

pub(super) fn fault_failure(fault: &str) -> Failure {
    debug(&format!("[gitBundle] {}", fault_text(fault)));
    Failure::Refused(fault_text(fault))
}

fn plain_or_absent(entry: Entry) -> bool {
    matches!(entry, Entry::Absent | Entry::File)
}

fn refs_plain(dir: &Path) -> bool {
    let names = match fs::read_dir(dir) {
        Ok(names) => names,
        Err(err) => return layout::code(&err) == Some("ENOENT"),
    };
    names.into_iter().all(|name| {
        let Ok(name) = name else { return false };
        let path = name.path();
        match layout::entry(&path) {
            Entry::File | Entry::Absent => true,
            Entry::Directory => refs_plain(&path),
            Entry::Other => false,
        }
    })
}

fn objects_plain(common_dir: &Path) -> bool {
    let objects = common_dir.join("objects");
    let Ok(names) = fs::read_dir(&objects) else { return false };
    let mut folders = Vec::new();
    for name in names {
        let Ok(name) = name else { return false };
        let Some(text) = name.file_name().to_str().map(str::to_string) else { return false };
        match layout::entry(&name.path()) {
            Entry::Directory => folders.push(text),
            Entry::File | Entry::Absent => {}
            Entry::Other => return false,
        }
    }
    if folders.len() > OBJECT_FOLDERS {
        return false;
    }
    let fanout = regex::Regex::new(r"(?i)^(?:pack|[0-9a-f]{2})$").expect("static regex");
    folders.iter().all(|folder| {
        let nested = !fanout.is_match(folder);
        let names = match fs::read_dir(objects.join(folder)) {
            Ok(names) => names,
            Err(err) => return layout::code(&err) == Some("ENOENT"),
        };
        names.into_iter().all(|name| {
            let Ok(name) = name else { return false };
            let Some(text) = name.file_name().to_str().map(str::to_string) else { return false };
            match fs::symlink_metadata(name.path()) {
                Ok(meta) => meta.file_type().is_file() || meta.is_dir() && (nested || text == "multi-pack-index.d"),
                Err(err) => layout::code(&err) == Some("ENOENT"),
            }
        })
    })
}

pub(super) fn mid_build(checked: &Checked, seed_refs: &[&str]) -> Option<&'static str> {
    let layout = &checked.layout;
    let (git_dir, common_dir) = (&layout.git_dir, &layout.common_dir);
    let now = layout::stamps(common_dir);
    let ref_parts = |name: &str| name.split('/').map(str::to_string).collect::<Vec<_>>();
    let under = |base: &Path, prefix: &[&str], name: &str| {
        let mut parts: Vec<String> = prefix.iter().map(|part| part.to_string()).collect();
        parts.extend(ref_parts(name));
        let parts: Vec<&str> = parts.iter().map(String::as_str).collect();
        layout::entry_under(base, &parts)
    };
    let checks: [(&'static str, Box<dyn Fn() -> bool + '_>); 9] = [
        ("work_tree_replaced", Box::new(|| checked.work_tree_id.as_ref().is_none_or(|id| layout::dir_id(&layout.work_tree).as_ref() == Some(id)))),
        (
            "git_dir_replaced",
            Box::new(|| {
                checked.git_dir_id.as_ref().is_none_or(|id| layout::dir_id(git_dir).as_ref() == Some(id))
                    && checked.common_dir_id.as_ref().is_none_or(|id| layout::dir_id(common_dir).as_ref() == Some(id))
                    && now.objects == checked.stamps.objects
            }),
        ),
        ("git_dir_head_not_plain", Box::new(|| layout::entry(&git_dir.join("HEAD")) == Entry::File)),
        ("git_dir_packed_refs_not_plain", Box::new(|| plain_or_absent(layout::entry_under(common_dir, &["packed-refs"])))),
        (
            "git_dir_refs_not_plain",
            Box::new(|| {
                ["heads", "tags", "remotes"].iter().all(|kind| {
                    let dir = common_dir.join("refs").join(kind);
                    match layout::entry(&dir) {
                        Entry::Absent | Entry::File => true,
                        Entry::Directory => refs_plain(&dir),
                        Entry::Other => false,
                    }
                })
            }),
        ),
        (
            "git_dir_logs_not_plain",
            Box::new(|| plain_or_absent(layout::entry_under(git_dir, &["logs", "HEAD"])) && seed_refs.iter().all(|name| plain_or_absent(under(common_dir, &["logs"], name)))),
        ),
        (
            "git_dir_tampered",
            Box::new(|| {
                layout::common_dir_named(layout::commondir_file(git_dir), git_dir).as_deref() == Some(common_dir.as_path())
                    && layout::entry(&common_dir.join("refs")) == Entry::Directory
                    && layout::entry(&common_dir.join("objects")) == Entry::Directory
                    && layout::entry(&common_dir.join("reftable")) == Entry::Absent
                    && seed_refs.iter().all(|name| plain_or_absent(under(common_dir, &[], name)))
            }),
        ),
        ("git_dir_objects_not_plain", Box::new(|| objects_plain(common_dir))),
        (
            "git_dir_objects_changed",
            Box::new(|| now.info == checked.stamps.info && now.pack == checked.stamps.pack && now.alternates == checked.stamps.alternates && now.http_alternates == checked.stamps.http_alternates),
        ),
    ];
    checks.iter().find(|(_, holds)| !holds()).map(|(fault, _)| *fault)
}

pub(super) fn root_unmoved(checked: &Checked, held_root: Option<&str>) -> bool {
    let (Some(held), Some(tree)) = (held_root, checked.work_tree_id.as_deref()) else { return false };
    held == tree
}

pub(crate) struct Refusal {
    pub why: String,
    pub cause: String,
}

fn open_plain(path: &Path, shown: &str, kind: &str, cap: u64) -> Result<Option<(fs::File, fs::Metadata)>, Refusal> {
    let refuse = |what: &str, fault: &str| {
        let cause = if fault == "replaced" {
            "other".to_string()
        } else if kind == "index" {
            format!("index_{fault}")
        } else if kind == "shared_index" {
            if fault == "too_large" { "shared_index_too_large".into() } else { "shared_index".into() }
        } else if fault == "link" || fault == "second_name" {
            format!("shallow_{fault}")
        } else {
            "shallow_other".into()
        };
        Refusal { why: format!("{shown} {what}"), cause }
    };
    let file = match fs::OpenOptions::new().read(true).custom_flags(crate::platform::O_NOFOLLOW | crate::platform::O_NONBLOCK).open(path) {
        Ok(file) => file,
        Err(err) => {
            return match layout::code(&err) {
                Some("ENOENT") => Ok(None),
                Some("ELOOP" | "EMLINK") => Err(refuse("is a symbolic link", "link")),
                code => Err(refuse(&format!("cannot be opened ({})", code.unwrap_or("no error code")), "other")),
            }
        }
    };
    let Ok(meta) = file.metadata() else { return Err(refuse("is not a regular file", "other")) };
    if !meta.file_type().is_file() {
        return Err(refuse("is not a regular file", "other"));
    }
    if meta.nlink() > 1 {
        return Err(refuse("has a second name (a hard link)", "second_name"));
    }
    if meta.nlink() != 1 {
        return Err(refuse("changed while it was read", "replaced"));
    }
    if meta.len() > cap {
        return Err(refuse(&format!("is larger than {} MiB, the most that is copied", cap / 1_048_576), "too_large"));
    }
    Ok(Some((file, meta)))
}

pub(crate) fn copy_plain(from: &Path, to: &Path, left: &mut i128, shown: &str, kind: &str, cap: u64) -> Result<Result<(), Refusal>, io::Error> {
    let (mut source, meta) = match open_plain(from, shown, kind, cap) {
        Ok(Some(found)) => found,
        Ok(None) => return Ok(Ok(())),
        Err(refusal) => return Ok(Err(refusal)),
    };
    *left -= meta.len() as i128;
    if *left < 0 {
        let cause = match kind {
            "index" => "index_too_large",
            "shared_index" => "shared_index",
            _ => "shallow_other",
        };
        return Ok(Err(Refusal { why: format!("{shown} and the other files to copy grew past 1.5 GiB"), cause: cause.into() }));
    }
    let mut dest = fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(to)?;
    let mut buffer = vec![0u8; 1 << 20];
    let mut copied: u64 = 0;
    while copied < meta.len() {
        let want = buffer.len().min((meta.len() - copied) as usize);
        let read = source.read(&mut buffer[..want])?;
        if read == 0 {
            break;
        }
        dest.write_all(&buffer[..read])?;
        copied += read as u64;
    }
    let now = SystemTime::now();
    let modified = meta.modified().ok().filter(|time| time.duration_since(SystemTime::UNIX_EPOCH).is_ok_and(|age| age.as_millis() >= 1000) && *time <= now).unwrap_or(now);
    dest.set_times(fs::FileTimes::new().set_accessed(modified).set_modified(modified))?;
    Ok(Ok(()))
}

fn started(pid: u32) -> String {
    #[cfg(target_os = "linux")]
    let text = crate::platform::process_start(pid).unwrap_or_default();
    #[cfg(not(target_os = "linux"))]
    let text = {
        let path: Vec<String> = crate::runtime_env::var("PATH").unwrap_or_default().split(':').filter(|dir| regex::Regex::new(r"^/bin/*$").expect("static regex").is_match(dir)).map(str::to_string).collect();
        let Some(ps) = path.iter().map(|dir| Path::new(dir).join("ps")).find(|ps| ps.is_file()) else { return String::new() };
        let output = crate::platform::command(ps)
            .args(["-o", "lstart=", "-p", &pid.to_string()])
            .env("LC_ALL", "C")
            .env("TZ", "UTC")
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output();
        let Ok(output) = output else { return String::new() };
        if !output.status.success() {
            return String::new();
        }
        String::from_utf8_lossy(&output.stdout).into_owned()
    };
    text.trim().chars().filter(char::is_ascii_alphanumeric).map(|c| c.to_ascii_lowercase()).take(24).collect()
}

fn alive(pid: u32) -> bool {
    let Ok(pid) = libc::pid_t::try_from(pid) else { return false };
    (unsafe { libc::kill(pid, 0) } == 0) || crate::platform::errno(&io::Error::last_os_error()) == Some(libc::EPERM)
}

fn owned_directory(meta: &fs::Metadata) -> bool {
    let uid = unsafe { libc::getuid() };
    meta.is_dir() && (meta.uid() == uid || meta.uid() == 0) && meta.mode() & 0o022 == 0
}

fn remove_private(dir: &Path, links: &[&str]) -> bool {
    let removed = (|| -> io::Result<()> {
        if !fs::symlink_metadata(dir).is_ok_and(|meta| meta.is_dir()) {
            return Ok(());
        }
        for name in links.iter().rev() {
            let path = dir.join(name);
            match fs::symlink_metadata(&path) {
                Ok(meta) if meta.file_type().is_symlink() => fs::remove_file(&path)?,
                Ok(meta) if meta.is_dir() && *name == "info" && fs::read_dir(&path)?.next().is_some() => {
                    return Err(io::Error::other("info is a non-empty directory, not a link"));
                }
                _ => {}
            }
        }
        fs::remove_dir_all(dir)
    })();
    match removed {
        Ok(()) => true,
        Err(err) => {
            debug(&format!("[builderGit] a private git directory is left in place ({}): {}", layout::code(&err).map_or_else(|| err.to_string(), str::to_string), dir.display()));
            false
        }
    }
}

fn sweep(root: &Path, root_id: Option<&str>) {
    let pattern = regex::Regex::new(r"^claude-seed-admin-([0-9]+)-([0-9a-z]*)-").expect("static regex");
    let examine_failed = |what: &str, err: &io::Error| {
        debug(&format!("[builderGit] sweeping {}: could not examine {what} ({})", root.display(), layout::code(err).map_or_else(|| err.to_string(), str::to_string)));
    };
    let names = match fs::read_dir(root) {
        Ok(names) => names,
        Err(err) => return examine_failed("the list of its entries", &err),
    };
    let mut removed = 0;
    for name in names.flatten() {
        let text = name.file_name().to_string_lossy().into_owned();
        let found = pattern.captures(&text);
        if found.is_none() && !text.starts_with("claude-seed-stage-") {
            continue;
        }
        let path = name.path();
        let meta = match fs::symlink_metadata(&path) {
            Ok(meta) => meta,
            Err(err) if layout::code(&err) == Some("ENOENT") => continue,
            Err(err) => {
                examine_failed(&text, &err);
                continue;
            }
        };
        if meta.modified().ok().and_then(|time| time.elapsed().ok()).is_none_or(|age| age < SWEEP_AGE) {
            continue;
        }
        if let Some(found) = &found {
            let pid: u32 = found[1].parse().unwrap_or(0);
            if alive(pid) {
                let recorded = &found[2];
                let now = if recorded.is_empty() { String::new() } else { started(pid) };
                if now.is_empty() || now == recorded {
                    continue;
                }
            }
        }
        let still = layout::dir_id(root).as_deref() == root_id && fs::symlink_metadata(root).is_ok_and(|meta| owned_directory(&meta));
        if !still {
            examine_failed(&text, &io::Error::other("seed-admin is no longer the directory that was checked"));
            continue;
        }
        if remove_private(&path, if found.is_none() { &[] } else { &["info", "objects"] }) {
            removed += 1;
        }
    }
    if removed > 0 {
        debug(&format!("[builderGit] removed {removed} folder(s) that killed builds left under {}", root.display()));
    }
}

fn home_errno(err: &io::Error, writes: bool) -> bool {
    let codes: &[&str] = if writes { &["EACCES", "EPERM", "EROFS", "EOPNOTSUPP", "ENOTSUP"] } else { &["EACCES", "EPERM", "EROFS", "EEXIST", "ENOTDIR", "ELOOP", "ENAMETOOLONG", "EOPNOTSUPP", "ENOTSUP"] };
    layout::code(err).is_some_and(|code| codes.contains(&code))
}

pub(crate) enum Placement {
    Placement(String),
    Home { home: PathBuf, detail: String, errno: Option<&'static str> },
    Other { detail: String, errno: Option<&'static str> },
}

const SETTINGS_HOME: [&str; 6] = ["CLAUDE_CONFIG_DIR", "HOME", "USERPROFILE", "HOMEDRIVE", "HOMEPATH", "CLAUDE_CODE_USE_COWORK_PLUGINS"];

pub(crate) fn private_dir(config_home: &Path, work_tree: &Path, git_dir: &Path, enclosing: &Path) -> Result<(PathBuf, PathBuf), Placement> {
    let config_home = config_home.to_path_buf();
    if !config_home.is_absolute() {
        return Err(Placement::Placement("the configuration home (CLAUDE_CONFIG_DIR) is not an absolute path".into()));
    }
    if SETTINGS_HOME.iter().any(|name| crate::runtime_env::var_os(name) != crate::config::launch_env_os(name)) {
        return Err(Placement::Placement("where your own settings are found (CLAUDE_CONFIG_DIR, the HOME it defaults from, or the cowork settings switch) changed after Claude Code started: set it in the shell, not a settings file, and restart".into()));
    }
    let root = crate::platform::canonicalize(&config_home).unwrap_or_else(|_| config_home.clone()).join("seed-admin");
    if [root.clone(), config_home.join("seed-admin")].iter().any(|dir| layout::inside(work_tree, dir) || layout::inside(enclosing, dir) || layout::inside(git_dir, dir)) {
        return Err(Placement::Placement("~/.claude/seed-admin lies inside this working tree or its repository".into()));
    }
    let failed = |err: io::Error, syscall: &str, path: &Path| {
        let detail = layout::node_error(&err, syscall, path);
        let errno = layout::code(&err);
        if home_errno(&err, false) { Placement::Home { home: config_home.clone(), detail, errno } } else { Placement::Other { detail, errno } }
    };
    if let Ok(meta) = fs::symlink_metadata(&root) {
        if meta.is_file() && meta.len() == 0 && meta.nlink() == 1 && meta.uid() == unsafe { libc::getuid() } {
            fs::remove_file(&root).map_err(|err| failed(err, "unlink", &root))?;
        }
    }
    fs::DirBuilder::new().recursive(true).mode(0o700).create(&root).map_err(|err| failed(err, "mkdir", &root))?;
    let root_id = layout::dir_id(&root);
    let plain = fs::symlink_metadata(&root).map_err(|err| failed(err, "lstat", &root))?;
    if !owned_directory(&plain) {
        return Err(Placement::Home { home: config_home.clone(), detail: format!("{} is not a plain directory of this user", config_home.join("seed-admin").display()), errno: None });
    }
    sweep(&root, root_id.as_deref());
    let pid = std::process::id();
    let template = root.join(format!("claude-seed-admin-{pid}-{}-XXXXXX", started(pid)));
    let mut bytes = template.to_string_lossy().into_owned().into_bytes();
    bytes.push(0);
    let made = unsafe { libc::mkdtemp(bytes.as_mut_ptr().cast()) };
    if made.is_null() {
        return Err(failed(io::Error::last_os_error(), "mkdtemp", &template));
    }
    bytes.pop();
    Ok((PathBuf::from(String::from_utf8_lossy(&bytes).into_owned()), config_home))
}

pub(super) struct Dir {
    pub path: PathBuf,
}

impl Drop for Dir {
    fn drop(&mut self) {
        remove_private(&self.path, &["info", "objects"]);
    }
}

struct SetupFailed {
    cause: String,
    detail: String,
    home: Option<PathBuf>,
    source: Option<AttributeSetting>,
}

impl SetupFailed {
    fn new(detail: impl Into<String>, cause: &str) -> SetupFailed {
        SetupFailed { cause: cause.into(), detail: detail.into(), home: None, source: None }
    }
}

fn config_quote(value: &str) -> String {
    format!("\"{}\"", value.replace('\\', "\\\\").replace('"', "\\\"").replace('\n', "\\n").replace('\t', "\\t").replace('\u{8}', "\\b"))
}

fn own_level_value(stdout: &str) -> (Option<String>, Option<String>, bool) {
    let fields: Vec<&str> = stdout.split('\0').collect();
    let triples: Vec<&[&str]> = (0..fields.len().saturating_sub(1) / 3).map(|index| &fields[3 * index..3 * index + 3]).collect();
    let own = |triple: &&[&str]| triple[0] == "global" || triple[0] == "system";
    let last = triples.iter().rev().find(|triple| own(triple));
    (last.map(|triple| triple[1].to_string()), last.map(|triple| triple[2].to_string()), triples.iter().any(|triple| !own(triple)))
}

fn make_private(root: &Path, checked: &Checked) -> Result<Dir, SetupFailed> {
    let layout = &checked.layout;
    let shown = |path: &Path| layout::shown_path(&layout.work_tree, path);
    let run = |args: &[&str]| git::hardened(root, Some(layout), args, &[], None);
    let shared: Vec<String> = fs::read_dir(&layout.git_dir)
        .map(|names| names.flatten().map(|name| name.file_name().to_string_lossy().into_owned()).filter(|name| regex::Regex::new(r"^sharedindex\.[0-9a-f]{40,64}$").expect("static regex").is_match(name)).collect())
        .unwrap_or_default();
    let mut copies: Vec<(PathBuf, String, &str)> = vec![(layout.git_dir.clone(), "index".into(), "index"), (layout.common_dir.clone(), "shallow".into(), "shallow")];
    copies.extend(shared.iter().take(SHARED_INDEX_CAP).map(|name| (layout.git_dir.clone(), name.clone(), "shared_index")));
    for (dir, name, kind) in &copies {
        let path = dir.join(name);
        if let Err(refusal) = open_plain(&path, &shown(&path), kind, FILE_CAP) {
            return Err(SetupFailed::new(refusal.why, &refusal.cause));
        }
    }
    let Some(found) = layout::attribute_source_env().or_else(|| checked.attribute_setting.clone()) else {
        return make_private_dir(checked, &copies, &shared, run);
    };
    Err(SetupFailed { cause: "attribute_source".into(), detail: layout::attribute_detail(&found), home: None, source: Some(found) })
}

fn make_private_dir(checked: &Checked, copies: &[(PathBuf, String, &str)], shared: &[String], run: impl Fn(&[&str]) -> git::GitOut) -> Result<Dir, SetupFailed> {
    let layout = &checked.layout;
    let shown = |path: &Path| layout::shown_path(&layout.work_tree, path);
    let head_file = layout.git_dir.join("HEAD");
    let read_head = || layout::one_line(layout::read_small(&head_file, false).ok().flatten().as_deref());
    let head = read_head();
    let common_config = layout.common_dir.join("config").to_string_lossy().into_owned();
    let format = run(&["rev-parse", "--show-object-format"]);
    let repository = run(&["config", "-z", "--show-origin", "--no-includes", "--file", &common_config, "--list"]);
    let refs = run(&["for-each-ref", "--format=%(objectname) %(refname) %(symref)", "refs/heads/", "refs/tags/", "refs/remotes/"]);
    let paths: Vec<git::GitOut> = PATH_SETTINGS.iter().map(|key| run(&["config", "-z", "--includes", "--show-scope", "--show-origin", "--type=path", "--get-all", key])).collect();
    let format = if format.code == 0 { format.text().trim().to_string() } else { String::new() };
    if format != "sha1" && format != "sha256" {
        return Err(SetupFailed::new("could not read the object format", "config"));
    }
    let packed_refs = layout.common_dir.join("packed-refs");
    let refs_dir = layout.common_dir.join("refs");
    if refs.code != 0 {
        return Err(SetupFailed::new(format!("could not list the refs ({} or a file under {} is unreadable or broken)", shown(&packed_refs), shown(&refs_dir)), "refs"));
    }
    let line = regex::Regex::new(r"(?s)^([0-9a-f]{40}(?:[0-9a-f]{24})?) (refs/[^\x00-\x20\x7f]+) (.*)$").expect("static regex");
    let mut carried = String::new();
    let mut symbolic: Vec<String> = Vec::new();
    for text in refs.text().split('\n') {
        let Some(caps) = line.captures(text) else { continue };
        if caps[3].is_empty() {
            carried.push_str(&format!("{} {}\n", &caps[1], &caps[2]));
        } else {
            symbolic.push(caps[2].to_string());
        }
    }
    if carried.contains('\u{FFFD}') {
        return Err(SetupFailed::new(format!("a branch or tag name in {} or under {} is not valid UTF-8", shown(&packed_refs), shown(&refs_dir)), "refs"));
    }
    let config_exists = layout::entry(&layout.common_dir.join("config")) != Entry::Absent;
    if repository.code != 0 && config_exists {
        return Err(SetupFailed::new("could not read the repository configuration", "config"));
    }
    let per_worktree = if layout.checkout_linked {
        false
    } else {
        let asked = run(&["config", "--file", &common_config, "--bool", "--default=false", "extensions.worktreeConfig"]);
        if asked.code != 0 {
            return Err(SetupFailed::new("could not read extensions.worktreeConfig", "config"));
        }
        asked.text().trim() == "true"
    };
    let worktree_file = layout.git_dir.join("config.worktree");
    let worktree = per_worktree.then(|| run(&["config", "-z", "--show-origin", "--no-includes", "--file", &worktree_file.to_string_lossy(), "--list"]));
    if worktree.as_ref().is_some_and(|out| out.code != 0) && layout::entry(&worktree_file) != Entry::Absent {
        return Err(SetupFailed::new("could not read the per-worktree configuration", "config"));
    }
    let mut core: Vec<layout::Listed> = Vec::new();
    for out in std::iter::once(&repository).chain(worktree.as_ref()) {
        if out.code == 0 {
            core.extend(layout::listed(&out.text()).into_iter().filter(|entry| CARRIED_CORE.contains(&entry.key.as_str())));
        }
    }
    if paths.iter().any(|out| out.code != 0 && out.exit_code != Some(1)) {
        return Err(SetupFailed::new("could not read the core.excludesFile or core.attributesFile setting from this checkout's git configuration", "config"));
    }
    let plain_value = regex::Regex::new(r"^[^\x00-\x1f\x7f]{1,4096}$").expect("static regex");
    let mut path_lines: Vec<String> = Vec::new();
    for (key, out) in PATH_SETTINGS.iter().zip(&paths) {
        if out.code != 0 {
            continue;
        }
        let (origin, value, passed_over) = own_level_value(&out.text());
        if passed_over {
            debug(&format!("[builderGit] {key} from the repository, a worktree or the command line is ignored under the private git directory: only the user's or the system's own value applies there"));
        }
        if let (Some(origin), Some(value)) = (origin, value) {
            if origin.starts_with("file:") && Path::new(&value).is_absolute() && plain_value.is_match(&value) && !value.contains('\u{FFFD}') {
                path_lines.push(format!("\t{} = \"{}\"", &key[5..], value.replace('\\', "\\\\").replace('"', "\\\"")));
            }
        }
    }
    let head_ok = head.as_deref().is_some_and(|head| {
        regex::Regex::new(r"^ref: refs/heads/[^\x00-\x20\x7f]+$").expect("static regex").is_match(head) || regex::Regex::new(r"^[0-9a-f]{40}(?:[0-9a-f]{24})?$").expect("static regex").is_match(head)
    });
    let Some(head) = head.filter(|_| head_ok) else {
        return Err(SetupFailed::new(format!("{} is not a branch or an object id", shown(&head_file)), "head"));
    };
    let branch = head.strip_prefix("ref: ");
    if symbolic.iter().any(|name| Some(name.as_str()) == branch.or(Some(head.as_str()))) {
        return Err(SetupFailed::new("it is checked out under a symbolic ref (a second name for another ref), and a branch is taken by its own name only", "symbolic_head"));
    }
    if let Some(branch) = branch {
        if !carried.contains(&format!(" {branch}\n")) && read_head().as_deref() != Some(head.as_str()) {
            return Err(SetupFailed::new(format!("{} changed while the branches were being read: most likely a branch was switched, renamed or deleted meanwhile", shown(&head_file)), "other"));
        }
    }
    if shared.len() > SHARED_INDEX_CAP {
        return Err(SetupFailed::new(format!("more than {SHARED_INDEX_CAP} split-index files (sharedindex.*) stand in {}", shown(&layout.git_dir)), "shared_index"));
    }
    let shared_total: u64 = shared.iter().map(|name| fs::metadata(layout.git_dir.join(name)).map_or(0, |meta| if meta.is_file() { meta.len() } else { 0 })).sum();
    if shared_total > SHARED_INDEX_TOTAL {
        return Err(SetupFailed::new(format!("the split-index files (sharedindex.*) in {} are too large to copy", shown(&layout.git_dir)), "shared_index"));
    }
    let (dir, config_home) = match private_dir(&crate::config::config_dir(), &layout.work_tree, &layout.git_dir, &layout::parent(&layout.common_dir)) {
        Ok(made) => made,
        Err(Placement::Placement(detail)) => return Err(SetupFailed::new(detail, "placement")),
        Err(Placement::Other { detail, .. }) => return Err(SetupFailed::new(detail, "other")),
        Err(Placement::Home { home, detail, .. }) => return Err(SetupFailed { cause: "home".into(), detail, home: Some(home), source: None }),
    };
    let made = Dir { path: dir.clone() };
    let mut left: i128 = SHARED_INDEX_TOTAL as i128 + 2 * FILE_CAP as i128;
    let while_writing = |err: &io::Error, syscall: &str, path: &Path| {
        let detail = layout::node_error(err, syscall, path);
        if home_errno(err, true) {
            SetupFailed { cause: "home".into(), detail, home: Some(config_home.clone()), source: None }
        } else {
            SetupFailed::new(format!("{} \u{2014} while writing under {}, where the copies take up to 1.5 GiB", layout::first_line(&detail), config_home.join("seed-admin").display()), "other")
        }
    };
    for (from_dir, name, kind) in copies {
        let from = from_dir.join(name);
        let to = dir.join(name);
        match copy_plain(&from, &to, &mut left, &shown(&from), kind, FILE_CAP) {
            Ok(Ok(())) => {}
            Ok(Err(refusal)) => return Err(SetupFailed::new(refusal.why, &refusal.cause)),
            Err(err) => return Err(while_writing(&err, "open", &to)),
        }
    }
    let mut config = vec![
        "[core]".to_string(),
        format!("\trepositoryformatversion = {}", if format == "sha256" { 1 } else { 0 }),
        "\tbare = false".into(),
        "\tlogallrefupdates = false".into(),
        "[gc]".into(),
        "\tauto = 0".into(),
        "\tautodetach = false".into(),
        "\tpruneexpire = never".into(),
        "[maintenance]".into(),
        "\tauto = false".into(),
        "[core]".into(),
    ];
    config.extend(core.iter().map(|entry| if entry.valueless { format!("\t{}", &entry.key[5..]) } else { format!("\t{} = {}", &entry.key[5..], config_quote(&entry.value)) }));
    config.extend(path_lines);
    config.push("\tlongpaths = true".into());
    if format == "sha256" {
        config.extend(["[extensions]".to_string(), "\tobjectformat = sha256".into()]);
    }
    config.push(String::new());
    let write_new = |path: &Path, text: &str| -> io::Result<()> {
        let mut file = fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(path)?;
        file.write_all(text.as_bytes())
    };
    let steps: [(&str, PathBuf, Box<dyn Fn() -> io::Result<()> + '_>); 6] = [
        ("open", dir.join("config"), Box::new(|| write_new(&dir.join("config"), &config.join("\n")))),
        ("open", dir.join("HEAD"), Box::new(|| write_new(&dir.join("HEAD"), &format!("{head}\n")))),
        ("symlink", dir.join("info"), Box::new(|| crate::platform::symlink(layout.common_dir.join("info"), dir.join("info")))),
        ("mkdir", dir.join("objects"), Box::new(|| fs::DirBuilder::new().mode(0o700).create(dir.join("objects")))),
        ("mkdir", dir.join("refs"), Box::new(|| fs::DirBuilder::new().mode(0o700).create(dir.join("refs")))),
        ("open", dir.join("packed-refs"), Box::new(|| write_new(&dir.join("packed-refs"), &carried))),
    ];
    for (syscall, path, step) in &steps {
        if let Err(err) = step() {
            return Err(while_writing(&err, syscall, path));
        }
    }
    let _ = fs::set_permissions(&dir, fs::Permissions::from_mode(0o700));
    Ok(made)
}

pub(super) fn make(root: &Path, checked: &Checked) -> Result<Dir, Failure> {
    let failed = match make_private(root, checked) {
        Ok(dir) => return Ok(dir),
        Err(failed) => failed,
    };
    debug(&format!("[gitBundle] could not set up the private git dir: {}", failed.detail.chars().take(200).collect::<String>()));
    if let Some(source) = &failed.source {
        return Err(Failure::Refused(layout::attribute_text(source)));
    }
    let detail = layout::clip(&layout::tn(&failed.detail), 300);
    Err(Failure::Refused(match failed.cause.as_str() {
        "symbolic_head" => format!("Not uploading this working tree: {detail}. Nothing was uploaded.{}", advice("symbolic_head")),
        "placement" => format!("Not uploading this working tree this way: the private git directory the upload must trust would stand where a cloud session can write \u{2014} {detail}. Nothing was uploaded; retry once that is changed."),
        "home" => {
            let home = failed.home.unwrap_or_else(crate::config::config_dir);
            format!(
                "Could not prepare a private git directory for the upload ({detail}), so nothing was uploaded. It is kept under your configuration home: check that {} is a writable directory of yours, and that {}, if it exists, is a directory only you can write. Look at it first: ls -ld, with no / after the name (tab completion adds one, and with it a link to a folder shows as a plain folder). A directory there holds scratch only and can be removed (rm -r, again with no /). A link or a file there is removed by its name (rm, with no -r and no / after the name). Then retry.",
                layout::th(&home.to_string_lossy()),
                layout::th(&home.join("seed-admin").to_string_lossy())
            )
        }
        cause => format!("Could not prepare a private git directory for the upload ({detail}), so nothing was uploaded. The upload builds from private copies of this checkout\u{2019}s HEAD, index and refs, and copies them only when they are ordinary files (no links, one name each).{}", advice(cause)),
    }))
}
