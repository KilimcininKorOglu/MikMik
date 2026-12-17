//! Seatbelt can distinguish a new checkout by its path, not by its age.
//! Snapshot existing checkouts before opening up the two permitted levels.
use std::path::{Path, PathBuf};
use std::{fs, io};

use super::{quote, resolve};

const GIT: &str = "[.][gG][iI][tT]";
const CLAUDE: &str = "[.][cC][lL][aA][uU][dD][eE]";

fn existing(root: &Path) -> io::Result<Vec<PathBuf>> {
    let mut repos = Vec::new();
    let mut pending = vec![(root.to_owned(), 0)];
    let mut budget = 8192usize;
    while let Some((dir, depth)) = pending.pop() {
        for entry in fs::read_dir(&dir)? {
            budget = budget.checked_sub(1).ok_or_else(|| io::Error::other("too many entries"))?;
            let entry = entry?;
            if entry.file_name().as_encoded_bytes().starts_with(b".") || !entry.file_type()?.is_dir() {
                continue;
            }
            let path = entry.path();
            if super::automount::is_automount_root(&path) || path.to_str().is_none() {
                return Err(io::Error::other("cannot check folder"));
            }
            match fs::symlink_metadata(path.join(".git")) {
                Ok(_) => repos.push(path.clone()),
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
            if depth == 0 {
                pending.push((path, depth + 1));
            }
        }
    }
    Ok(repos)
}

pub(super) fn profile(lines: &mut Vec<String>, cwd: &Path, enabled: bool, allow_config: bool, tag: &str) {
    let config = if allow_config { "" } else { "|config" };
    // Worktree admin folders have their own per-session carve-outs. Do not
    // override those with a blanket deny for every .git/worktrees.
    let sensitive = format!("/{GIT}/(hooks|modules|config[.]lock|config[.]worktree([.]lock)?|commondir|info/exclude|glab-cli{config})(/|$)");
    let mut filter = format!("(regex #\"{sensitive}\")");
    let mut moves = vec![format!("(require-all (vnode-type DIRECTORY) (regex #\"/{CLAUDE}(/|$)\"))")];
    if enabled {
        let cwd = resolve(cwd);
        moves.push(format!("(literal {})", quote(&cwd.join(".git").to_string_lossy())));
        if let Some((root, repos)) = cwd.to_str().filter(|root| !root.contains(['"', '\\', '\n', '\r']))
            .and_then(|root| Some((root, existing(&cwd).ok()?))) {
            let escaped = regex::escape(root.trim_end_matches('/'));
            let allowed = format!("^{escaped}/[^./][^/]*(/[^./][^/]*)?/{GIT}/");
            filter = format!("(require-all {filter} (require-not (regex #\"{allowed}\")))");
            for repo in repos {
                let git = repo.join(".git");
                for name in super::GIT_DIR_DENIES.into_iter().chain((!allow_config).then_some("config")) {
                    lines.push(format!("(deny file-write* (subpath {}) (with message {}))", quote(&git.join(name).to_string_lossy()), quote(tag)));
                }
                for path in git.ancestors().take_while(|path| *path != cwd) {
                    moves.push(format!("(literal {})", quote(&path.to_string_lossy())));
                }
            }
        }
    }
    lines.push(format!("(deny file-write* {filter} (with message {}))", quote(tag)));
    lines.push(format!("(deny file-write* (regex #\"/{CLAUDE}/(settings([.]local)?[.]json|skills|agents|commands|hooks|workflows|routines|output-styles|launch[.]json)(/|$)\") (with message {}))", quote(tag)));
    lines.push(format!("(deny file-write-unlink {} (with message {}))", moves.join(" "), quote(tag)));
}

#[cfg(target_os = "macos")]
mod checkout {
    use super::*;
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    use std::sync::LazyLock;

    type Identity = (u64, u64);
    // An overlapping command makes attribution ambiguous for *both*
    // owners, even if one is cancelled or exits before the other.
    static ACTIVE: LazyLock<parking_lot::Mutex<std::collections::HashMap<Identity, (usize, bool)>>> = LazyLock::new(Default::default);

    pub(crate) struct Checkout {
        dir: fs::File,
        cwd: PathBuf,
        id: Identity,
    }

    impl Drop for Checkout {
        fn drop(&mut self) {
            let mut active = ACTIVE.lock();
            let entry = active.get_mut(&self.id).unwrap();
            entry.0 -= 1;
            if entry.0 == 0 {
                active.remove(&self.id);
            }
        }
    }

    impl Checkout {
        pub(crate) fn before(cwd: &Path) -> Option<Self> {
            let cwd = resolve(cwd);
            if !cwd.ancestors().skip(1).any(|dir| dir.join(".git").exists()) {
                return None;
            }
            let dir = fs::OpenOptions::new().read(true).custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW).open(&cwd).ok()?;
            let meta = dir.metadata().ok()?;
            let id = (meta.dev(), meta.ino());
            let mut active = ACTIVE.lock();
            if let Some(entry) = active.get_mut(&id) {
                // The earlier command may already have created .git. The
                // second caller must not inherit or move that entry.
                entry.1 = true;
            }
            // Never follow, move or remove a pre-existing .git, even if
            // dangling. An unreadable location is not an absent one.
            let mut stat = std::mem::MaybeUninit::<libc::stat>::uninit();
            // SAFETY: stat is writable and the descriptor stays open through
            // finish. Look up the same entry even if the parent moves.
            if unsafe { libc::fstatat(dir.as_raw_fd(), c".git".as_ptr(), stat.as_mut_ptr(), libc::AT_SYMLINK_NOFOLLOW) } != 0
                && io::Error::last_os_error().kind() == io::ErrorKind::NotFound {
                active.entry(id).or_default().0 += 1;
                Some(Self { dir, cwd, id })
            } else {
                None
            }
        }

        pub(crate) fn finish(self) -> Option<String> {
            let active = ACTIVE.lock();
            if active.get(&self.id) != Some(&(1, false)) {
                return None;
            }
            let current = fs::symlink_metadata(&self.cwd).ok()?;
            if !current.is_dir() || (current.dev(), current.ino()) != self.id {
                return None;
            }
            let fd = self.dir.as_raw_fd();
            let name = format!(".git.claude-sandbox-quarantine-{}", &uuid::Uuid::new_v4().simple().to_string()[..12]);
            let to = std::ffi::CString::new(name.as_str()).unwrap();
            // SAFETY: both names are single components relative to a live
            // descriptor. Never follow a replacement parent or overwrite data.
            if unsafe { libc::renameatx_np(fd, c".git".as_ptr(), fd, to.as_ptr(), libc::RENAME_EXCL) } == 0 {
                Some(format!("Sandbox moved a .git in \"{}\" to {name}. Read it first. If you made it, rename it to .git after this session ends. If not, delete it.", self.cwd.display()))
            } else if io::Error::last_os_error().kind() != io::ErrorKind::NotFound
                // SAFETY: the kernel refuses anything but an empty folder.
                && unsafe { libc::unlinkat(fd, c".git".as_ptr(), libc::AT_REMOVEDIR) } == 0 {
                Some(format!("Sandbox removed a .git from \"{}\". If it was yours, make it again after this session ends.", self.cwd.display()))
            } else {
                None
            }
        }
    }

    #[test]
    fn overlapping_commands_cannot_quarantine_each_others_checkout() {
        let root = crate::runtime_env::temp_dir().join(format!("repo-watch-{}", uuid::Uuid::new_v4()));
        let cwd = root.join("nested");
        fs::create_dir_all(root.join(".git")).unwrap();
        fs::create_dir_all(&cwd).unwrap();
        let a = Checkout::before(&cwd).unwrap();
        let b = Checkout::before(&cwd).unwrap();
        fs::write(cwd.join(".git"), "concurrent work").unwrap();
        assert!(a.finish().is_none());
        assert!(b.finish().is_none());
        assert!(Checkout::before(&cwd).is_none());
        assert_eq!(fs::read_to_string(cwd.join(".git")).unwrap(), "concurrent work");
        fs::remove_file(cwd.join(".git")).unwrap();
        let cancelled = Checkout::before(&cwd).unwrap();
        fs::write(cwd.join(".git"), "outside edit").unwrap();
        drop(cancelled);
        assert_eq!(fs::read_to_string(cwd.join(".git")).unwrap(), "outside edit");
        fs::remove_file(cwd.join(".git")).unwrap();
        let moved = Checkout::before(&cwd).unwrap();
        fs::rename(&cwd, root.join("old")).unwrap();
        fs::create_dir_all(&cwd).unwrap();
        fs::write(cwd.join(".git"), "replacement").unwrap();
        assert!(moved.finish().is_none());
        assert_eq!(fs::read_to_string(cwd.join(".git")).unwrap(), "replacement");
        fs::remove_file(cwd.join(".git")).unwrap();
        let owner = Checkout::before(&cwd).unwrap();
        fs::write(cwd.join(".git"), "new").unwrap();
        let notice = owner.finish().unwrap();
        let name = notice.split_once(" to ").unwrap().1.split_once(". Read").unwrap().0;
        assert_eq!(fs::read_to_string(cwd.join(name)).unwrap(), "new");
        fs::remove_dir_all(root).unwrap();
    }
}

#[cfg(target_os = "macos")]
pub(crate) use checkout::Checkout;

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn repository_exception_excludes_dot_folders_and_existing_checkouts() {
        let root = std::env::temp_dir().join(format!("repo-profile-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(root.join("a/b/.git")).unwrap();
        fs::create_dir_all(root.join("linked")).unwrap();
        fs::write(root.join("linked/.git"), "gitdir: ../repo").unwrap();
        let root = resolve(&root);
        let mut lines = vec![];
        profile(&mut lines, &root, true, false, "tag");
        let text = lines.join("\n");
        for path in ["a/b/.git/config", "linked/.git/hooks"] {
            assert!(text.contains(&format!("(subpath {})", quote(&root.join(path).to_string_lossy()))));
        }
        assert!(text.contains(&format!("(literal {})", quote(&root.join("a").to_string_lossy()))));
        let allowed = text.split("(require-not (regex #\"").nth(1).unwrap().split('"').next().unwrap();
        let re = regex::Regex::new(allowed).unwrap();
        for path in ["new/.git/hooks", "a/new/.git/config"] { assert!(re.is_match(&root.join(path).to_string_lossy())); }
        for path in [".git/config", ".a/new/.git/config", "a/.hidden/.git/hooks", "a/b/c/.git/config"] { assert!(!re.is_match(&root.join(path).to_string_lossy())); }
        lines.clear();
        profile(&mut lines, &root, false, false, "tag");
        assert!(!lines.join("\n").contains("require-not"));
        fs::remove_dir_all(root).unwrap();
    }
}
