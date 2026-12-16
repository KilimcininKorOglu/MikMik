use std::fs::{self, Metadata};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use std::sync::OnceLock;

static LINKED_WORKTREE_GATE: OnceLock<fn() -> bool> = OnceLock::new();

pub fn set_linked_worktree_gate(gate: fn() -> bool) {
    let _ = LINKED_WORKTREE_GATE.set(gate);
}

const GIT_FILE_LIMIT: u64 = 4096;
const HEAD_LIMIT: u64 = 4096;
const COMMONDIR_LIMIT: u64 = 65_536;
const OWN_COMMONDIR_LIMIT: u64 = 4;
const CONFIG_LIMIT: u64 = 1_000_000;
#[cfg(target_os = "linux")]
const ENAMETOOLONG: i32 = 36;
#[cfg(not(target_os = "linux"))]
const ENAMETOOLONG: i32 = 63;

pub fn runs_git(command: &str) -> bool {
    static GIT: std::sync::LazyLock<fancy_regex::Regex> = std::sync::LazyLock::new(|| fancy_regex::Regex::new(r"(?i)\bgit\b").expect("git pattern"));
    match super::analyze::analyze(command) {
        super::analyze::Outcome::Simple(simple) => simple.commands.iter().any(|command| GIT.is_match(&command.argv.join(" ")).unwrap_or(false)),
        _ => true,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Hazard {
    BareIndicators,
    Plantable,
    Oversized,
}

pub fn bare_indicators(cwd: &Path) -> bool {
    layout(cwd, true) == Some(Hazard::BareIndicators)
}

pub fn hazard(cwd: &Path) -> Option<Hazard> {
    layout(cwd, false)
}

#[derive(Clone, Copy, PartialEq)]
enum DotGit {
    Trusted,
    None,
    Plantable,
    Oversized,
}

struct Within {
    folder: String,
}

impl Within {
    fn holds(&self, path: &Path) -> bool {
        let path = path.to_string_lossy().to_lowercase();
        let sep = std::path::MAIN_SEPARATOR;
        path == self.folder || path.starts_with(&if self.folder.ends_with(sep) { self.folder.clone() } else { format!("{}{sep}", self.folder) })
    }

    fn plantable(&self, path: &Path) -> bool {
        self.holds(path) || !path.components().any(|part| part.as_os_str().to_string_lossy().to_lowercase() == ".git")
    }
}

fn layout(cwd: &Path, needs_head: bool) -> Option<Hazard> {
    let real = crate::platform::canonicalize(cwd).ok();
    let within = Within { folder: real.as_deref().unwrap_or(cwd).to_string_lossy().to_lowercase() };
    let mut first = real.as_deref() == Some(cwd);
    let mut unseen = false;
    let mut passed = false;
    let mut read = |dir: &Path| {
        let found = dot_git(dir, &mut first, needs_head, &within, &mut unseen);
        if needs_head && matches!(found, DotGit::Plantable | DotGit::Oversized) {
            passed = true;
            return DotGit::None;
        }
        found
    };
    match read(cwd) {
        DotGit::Plantable => return Some(Hazard::Plantable),
        DotGit::Oversized => return Some(Hazard::Oversized),
        DotGit::Trusted => return None,
        DotGit::None => {}
    }
    let mut dir = cwd.to_path_buf();
    loop {
        if !autofs_map_root(&dir) && indicators(&dir, needs_head) {
            return Some(Hazard::BareIndicators);
        }
        let Some(parent) = dir.parent().map(Path::to_path_buf) else { break };
        if parent == dir {
            break;
        }
        match if autofs_map_root(&parent) { DotGit::None } else { read(&parent) } {
            DotGit::Trusted => return (unseen || passed).then_some(Hazard::Plantable),
            DotGit::Plantable => return Some(Hazard::Plantable),
            DotGit::Oversized => return Some(Hazard::Oversized),
            DotGit::None => {}
        }
        dir = parent;
    }
    (unseen || passed).then_some(Hazard::Plantable)
}

fn indicators(dir: &Path, needs_head: bool) -> bool {
    #[derive(PartialEq)]
    enum Seen {
        Folder,
        Other,
        Absent,
    }
    if !needs_head {
        if fs::symlink_metadata(dir.join("HEAD")).is_ok_and(|meta| meta.is_file() || meta.file_type().is_symlink()) {
            return true;
        }
        return ["objects", "refs"].iter().any(|name| match fs::symlink_metadata(dir.join(name)) {
            Ok(_) => true,
            Err(error) => error.raw_os_error() == Some(ENAMETOOLONG),
        });
    }
    let seen = |name: &str| match fs::symlink_metadata(dir.join(name)) {
        Ok(meta) if meta.is_dir() => Seen::Folder,
        Ok(_) => Seen::Other,
        Err(error) if not_found(&error) => Seen::Absent,
        Err(_) => Seen::Other,
    };
    seen("HEAD") == Seen::Other && (seen("refs") != Seen::Absent || seen("commondir") != Seen::Absent)
}

fn dot_git(dir: &Path, first: &mut bool, needs_head: bool, within: &Within, unseen: &mut bool) -> DotGit {
    let git = dir.join(".git");
    let Ok(meta) = fs::symlink_metadata(&git) else { return DotGit::None };
    let own = std::mem::replace(first, false);
    if meta.file_type().is_symlink() {
        let Ok(target) = fs::read_link(&git) else { return DotGit::Plantable };
        return points_at_repository(&dir.join(target), Kind::Symlink, needs_head, within);
    }
    if meta.is_file() {
        if meta.len() > GIT_FILE_LIMIT {
            return DotGit::Oversized;
        }
        let Ok(bytes) = fs::read(&git) else { return DotGit::None };
        let text = String::from_utf8_lossy(&bytes).into_owned();
        if text.contains('\0') {
            return DotGit::Plantable;
        }
        let Some(target) = text.strip_prefix("gitdir: ") else { return DotGit::None };
        return points_at_repository(&dir.join(target.trim_end_matches(['\r', '\n'])), Kind::GitFile, needs_head, within);
    }
    if meta.is_dir() {
        let valid = admin_folder(&git);
        let commondir = match fs::symlink_metadata(git.join("commondir")) {
            Ok(_) => true,
            Err(error) if not_found(&error) => false,
            Err(error) if valid || error.kind() != ErrorKind::PermissionDenied => {
                if valid || !needs_head {
                    return DotGit::Plantable;
                }
                *unseen = true;
                false
            }
            Err(_) => false,
        };
        if commondir && !(valid && own && linked_admin_folder(&git)) {
            return DotGit::Plantable;
        }
        return if valid { DotGit::Trusted } else { DotGit::None };
    }
    DotGit::None
}

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Symlink,
    GitFile,
}

fn points_at_repository(target: &Path, kind: Kind, needs_head: bool, within: &Within) -> DotGit {
    let Some(target) = canonical(target) else { return DotGit::Plantable };
    if !needs_head && within.plantable(&target) {
        return DotGit::Plantable;
    }
    if kind == Kind::Symlink && fs::symlink_metadata(&target).map_or(true, |meta| meta.is_file()) {
        return DotGit::Plantable;
    }
    let commondir = target.join("commondir");
    let common = match fs::symlink_metadata(&commondir) {
        Ok(meta) if !meta.is_file() => return DotGit::Plantable,
        Ok(_) => {
            let Some(text) = read_regular(&commondir, COMMONDIR_LIMIT) else { return DotGit::Plantable };
            let named = text.trim_end_matches(['\n', '\r']);
            if named.is_empty() || named.contains('\0') {
                return DotGit::Plantable;
            }
            let Some(common) = canonical(&target.join(named)) else { return DotGit::Plantable };
            if !needs_head && within.plantable(&common) {
                return DotGit::Plantable;
            }
            common
        }
        Err(error) if not_found(&error) => target.clone(),
        Err(_) => return DotGit::Plantable,
    };
    if head_names_a_commit(&target, kind) && (kind == Kind::GitFile || stores(&common)) {
        DotGit::Trusted
    } else {
        DotGit::None
    }
}

fn head_names_a_commit(dir: &Path, kind: Kind) -> bool {
    let head = dir.join("HEAD");
    let Ok(meta) = fs::symlink_metadata(&head) else { return false };
    if cfg!(unix) && kind == Kind::GitFile && meta.file_type().is_symlink() {
        return fs::read_link(&head).is_ok_and(|target| target.to_string_lossy().starts_with("refs/"));
    }
    head_file(&head, &meta)
}

fn head_file(head: &Path, meta: &Metadata) -> bool {
    static NAMED: std::sync::LazyLock<fancy_regex::Regex> =
        std::sync::LazyLock::new(|| fancy_regex::Regex::new(r"^(?:ref:[ \t]*refs/|[0-9a-f]{40}(?:[0-9a-f]{24})?[ \t\n\r]*$)").expect("head pattern"));
    if !meta.is_file() || meta.len() > HEAD_LIMIT {
        return false;
    }
    let Ok(bytes) = fs::read(head) else { return false };
    let text: String = String::from_utf8_lossy(&bytes).chars().take(255).collect();
    NAMED.is_match(&text).unwrap_or(false)
}

fn admin_folder(dir: &Path) -> bool {
    let head = dir.join("HEAD");
    fs::symlink_metadata(&head).is_ok_and(|meta| head_file(&head, &meta)) && stores(dir)
}

fn stores(dir: &Path) -> bool {
    ["objects", "refs"].iter().all(|name| {
        let path = dir.join(name);
        let Ok(meta) = fs::symlink_metadata(&path) else { return false };
        let folder = if meta.file_type().is_symlink() {
            let inside = canonical(&path).zip(canonical(dir)).is_some_and(|(target, root)| target.starts_with(root));
            inside && fs::metadata(&path).is_ok_and(|meta| meta.is_dir())
        } else {
            meta.is_dir()
        };
        folder && searchable(&path)
    })
}

fn searchable(path: &Path) -> bool {
    fs::metadata(path.join(".")).is_ok()
}

fn linked_admin_folder(git: &Path) -> bool {
    static OWN: std::sync::LazyLock<fancy_regex::Regex> = std::sync::LazyLock::new(|| fancy_regex::Regex::new(r"^\.(?:/\.?)?\n?$").expect("commondir pattern"));
    static LAYOUT: std::sync::LazyLock<fancy_regex::Regex> = std::sync::LazyLock::new(|| {
        fancy_regex::Regex::new(r"(?im)(^|\])[^\S\n\r\x{2028}\x{2029}]*(worktree\b|bare\b(?![ \t]*=[ \t]*false[ \t]*(?:[#;]|\r?(?:\n|(?![\s\S])))))").expect("layout pattern")
    });
    if cfg!(windows) || !LINKED_WORKTREE_GATE.get().is_none_or(|gate| gate()) {
        return false;
    }
    let Some(commondir) = single_link_file(&git.join("commondir"), OWN_COMMONDIR_LIMIT) else { return false };
    if !OWN.is_match(&commondir).unwrap_or(false) {
        return false;
    }
    let config = git.join("config");
    let escapes = fs::symlink_metadata(&config).is_ok_and(|meta| meta.file_type().is_symlink());
    let Some(text) = (!escapes).then(|| read_regular(&config, CONFIG_LIMIT)).flatten() else { return false };
    !text.contains('\0') && !LAYOUT.is_match(&text).unwrap_or(true)
}

fn single_link_file(path: &Path, limit: u64) -> Option<String> {
    let meta = fs::symlink_metadata(path).ok()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if meta.nlink() != 1 {
            return None;
        }
    }
    if !meta.is_file() || meta.len() > limit {
        return None;
    }
    let bytes = fs::read(path).ok()?;
    (bytes.len() as u64 == meta.len()).then(|| String::from_utf8_lossy(&bytes).into_owned())
}

fn read_regular(path: &Path, limit: u64) -> Option<String> {
    let meta = fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() > limit {
        return None;
    }
    let bytes = fs::read(path).ok()?;
    (bytes.len() as u64 <= limit).then(|| String::from_utf8_lossy(&bytes).into_owned())
}

fn canonical(path: &Path) -> Option<PathBuf> {
    if path.to_string_lossy().contains('\u{FFFD}') {
        return None;
    }
    let real = crate::platform::canonicalize(path).ok()?;
    (!real.to_string_lossy().contains('\u{FFFD}')).then_some(real)
}

fn not_found(error: &std::io::Error) -> bool {
    error.kind() == ErrorKind::NotFound || error.kind() == ErrorKind::NotADirectory
}

#[cfg(target_os = "linux")]
fn autofs_map_root(dir: &Path) -> bool {
    if dir == Path::new("/") || dir.parent() != Some(Path::new("/")) {
        return false;
    }
    // The mount table names the folder as an `autofs` mount point.
    let Ok(mounts) = fs::read_to_string("/proc/self/mounts") else { return false };
    let dir = dir.to_string_lossy();
    mounts.lines().any(|line| {
        let mut fields = line.split(' ').skip(1);
        fields.next() == Some(dir.as_ref()) && fields.next() == Some("autofs")
    })
}

#[cfg(not(target_os = "linux"))]
fn autofs_map_root(_dir: &Path) -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    fn folder() -> PathBuf {
        let root = std::env::temp_dir().join(format!("bare-git-{}", uuid::Uuid::new_v4().simple()));
        fs::create_dir_all(&root).unwrap();
        crate::platform::canonicalize(&root).unwrap()
    }

    #[test]
    fn a_head_beside_refs_is_a_bare_repository_until_a_checkout_answers() {
        let root = folder();
        fs::write(root.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        fs::create_dir_all(root.join("refs/heads")).unwrap();
        fs::create_dir_all(root.join("objects")).unwrap();
        let work = root.join("worktrees-like/sub");
        fs::create_dir_all(&work).unwrap();
        assert!(bare_indicators(&root));
        assert!(bare_indicators(&work));
        let checkout = root.join("checkout");
        fs::create_dir_all(checkout.join(".git/refs/heads")).unwrap();
        fs::create_dir_all(checkout.join(".git/objects")).unwrap();
        fs::write(checkout.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
        fs::create_dir_all(checkout.join("src")).unwrap();
        assert!(!bare_indicators(&checkout.join("src")));
        let plain = folder();
        assert!(!bare_indicators(&plain), "a plain folder outside any repository has no indicators");
        assert!(runs_git("git status"));
        assert!(runs_git("echo $(GIT status)"));
        assert!(!runs_git("ls -la"));
        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_dir_all(&plain);
    }

    #[test]
    fn the_bash_tool_reads_any_head_or_store_as_a_bare_layout() {
        let root = folder();
        fs::create_dir_all(root.join("loose/refs")).unwrap();
        assert_eq!(hazard(&root.join("loose")), Some(Hazard::BareIndicators));
        assert!(!bare_indicators(&root.join("loose")), "a skill's walk needs a HEAD beside it");
        let planted = root.join("planted");
        fs::create_dir_all(planted.join("admin/refs")).unwrap();
        fs::create_dir_all(planted.join("admin/objects")).unwrap();
        fs::write(planted.join("admin/HEAD"), "ref: refs/heads/main\n").unwrap();
        fs::write(planted.join(".git"), "gitdir: admin\n").unwrap();
        assert_eq!(hazard(&planted), Some(Hazard::Plantable));
        let big = root.join("big");
        fs::create_dir_all(&big).unwrap();
        fs::write(big.join(".git"), "x".repeat(5000)).unwrap();
        assert_eq!(hazard(&big), Some(Hazard::Oversized));
        let checkout = root.join("checkout");
        fs::create_dir_all(checkout.join(".git/refs/heads")).unwrap();
        fs::create_dir_all(checkout.join(".git/objects")).unwrap();
        fs::write(checkout.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
        fs::create_dir_all(checkout.join("src")).unwrap();
        assert_eq!(hazard(&checkout.join("src")), None);
        let _ = fs::remove_dir_all(&root);
    }
}

