use std::fs;
#[cfg(not(unix))]
use crate::platform::DirBuilderExt;
#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

const ADVICE: &str = "Set CLAUDE_CODE_TMPDIR to a directory you control, or ask an administrator to remove it.";

pub fn base() -> PathBuf {
    crate::platform::temp_base()
}

fn uid() -> u32 {
    crate::platform::getuid().unwrap_or(0)
}

#[cfg(unix)]
fn owned_by_another(dir: &str, owner: u32) -> String {
    format!(
        "Temp directory {dir} is owned by uid {owner}, expected {}. Refusing to use it \u{2014} another user may have pre-created it. {ADVICE}",
        uid()
    )
}

#[cfg(unix)]
pub fn verify(dir: &Path) -> Result<(), String> {
    let shown = dir.display().to_string();
    let trimmed = PathBuf::from(shown.trim_end_matches('/'));
    let trimmed = if trimmed.as_os_str().is_empty() { dir.to_path_buf() } else { trimmed };
    let file = match fs::OpenOptions::new().read(true).custom_flags(crate::platform::O_DIRECTORY | crate::platform::O_NOFOLLOW).open(&trimmed) {
        Ok(file) => file,
        Err(error) => {
            return Err(match crate::platform::errno(&error) {
                Some(libc::ELOOP | libc::ENOTDIR) => format!(
                    "Temp directory {shown} is not a directory (may be an attacker-planted symlink). Refusing to use it. {ADVICE}"
                ),
                Some(libc::EACCES) => match fs::symlink_metadata(&trimmed).ok().map(|meta| meta.uid()).filter(|owner| *owner != uid()) {
                    Some(owner) => owned_by_another(&shown, owner),
                    None => format!(
                        "Temp directory {shown} is not readable (its mode may have been altered, or a path component denies search). Refusing to use it \u{2014} restore its permissions (chmod 0700) or remove it. {ADVICE}"
                    ),
                },
                _ => error.to_string(),
            });
        }
    };
    let meta = file.metadata().map_err(|error| error.to_string())?;
    if meta.uid() != uid() {
        let contained_root = uid() == 0 && crate::runtime_env::var_os("CLAUDE_CODE_CONTAINER_ID").is_some_and(|id| !id.is_empty());
        if contained_root {
            return Ok(());
        }
        return Err(owned_by_another(&shown, meta.uid()));
    }
    if meta.mode() & 0o777 != 0o700 {
        file.set_permissions(fs::Permissions::from_mode(0o700)).map_err(|error| error.to_string())?;
    }
    Ok(())
}

#[cfg(not(unix))]
pub fn verify(_dir: &Path) -> Result<(), String> {
    Ok(())
}

/// A new directory in `parent` that only this user can open (`mkdtemp`).
#[cfg(unix)]
pub fn make_temp_dir(parent: &Path, prefix: &str) -> std::io::Result<PathBuf> {
    use std::os::unix::ffi::OsStrExt;
    let template = parent.join(format!("{prefix}XXXXXX"));
    let mut bytes = template.as_os_str().as_bytes().to_vec();
    bytes.push(0);
    // SAFETY: `bytes` is a NUL-terminated, writable template.
    let made = unsafe { libc::mkdtemp(bytes.as_mut_ptr().cast()) };
    if made.is_null() {
        return Err(std::io::Error::last_os_error());
    }
    bytes.pop();
    Ok(PathBuf::from(std::ffi::OsStr::from_bytes(&bytes)))
}

#[cfg(not(unix))]
pub fn make_temp_dir(parent: &Path, prefix: &str) -> std::io::Result<PathBuf> {
    for attempt in 0..100u32 {
        let candidate = parent.join(format!("{prefix}{:06}", (std::process::id() ^ attempt) % 1_000_000));
        match std::fs::create_dir(&candidate) {
            Ok(()) => return Ok(candidate),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    }
    Err(std::io::Error::from(std::io::ErrorKind::AlreadyExists))
}

pub fn root_path() -> PathBuf {
    base().join(format!("claude-{}", uid()))
}

static ENSURED: std::sync::Mutex<Option<PathBuf>> = std::sync::Mutex::new(None);

pub fn ensure() -> Result<PathBuf, String> {
    let base = base();
    let root = root_path();
    if ENSURED.lock().ok().is_some_and(|held| held.as_deref() == Some(root.as_path())) {
        return Ok(root);
    }
    // Without `process.getuid` (Windows) `T` ignores the creation's error.
    #[cfg(not(unix))]
    let _ = fs::DirBuilder::new().recursive(true).mode(0o700).create(&root);
    #[cfg(unix)]
    if let Err(error) = fs::DirBuilder::new().recursive(true).mode(0o700).create(&root) {
        return Err(match crate::platform::errno(&error) {
            Some(code @ (libc::ENOSPC | libc::EDQUOT)) => {
                let name = if code == libc::EDQUOT { "EDQUOT" } else { "ENOSPC" };
                let cause = if code == libc::EDQUOT {
                    format!("your disk quota on the volume holding {} is used up ({name})", base.display())
                } else {
                    format!("the volume holding {} is full ({name})", base.display())
                };
                format!(
                    "MikMik's temporary directory {} could not be created: {cause}. Free space on that volume, or set CLAUDE_CODE_TMPDIR to a directory on another one, then try again.",
                    root.display()
                )
            }
            _ => error.to_string(),
        });
    }
    verify(&root)?;
    if let Ok(mut held) = ENSURED.lock() {
        *held = Some(root.clone());
    }
    Ok(root)
}

pub fn plugin_tool_staging() -> Result<PathBuf, String> {
    let root = ensure()?;
    fs::DirBuilder::new().recursive(true).mode(0o700).create(&root).map_err(|error| error.to_string())?;
    verify(&root)?;
    let staging = root.join("plugin-tool-staging");
    fs::DirBuilder::new().recursive(true).mode(0o700).create(&staging).map_err(|error| error.to_string())?;
    verify(&staging)?;
    Ok(staging)
}

pub fn host_root() -> Result<PathBuf, String> {
    let root = ensure()?;
    let real = crate::platform::canonicalize(&root).unwrap_or(root);
    let parent = real.parent().map(Path::to_path_buf).unwrap_or_else(|| PathBuf::from("/"));
    Ok(parent.join(format!("claude-host-{}", uid())))
}

fn create_host_root(path: &Path) -> Result<Option<&'static str>, std::io::Error> {
    match fs::DirBuilder::new().mode(0o700).create(path) {
        Ok(()) => Ok(None),
        Err(error) => match crate::platform::errno(&error) {
            #[cfg(unix)]
            Some(libc::EDQUOT) => Ok(Some("EDQUOT")),
            Some(libc::EIO) => Ok(Some("EIO")),
            Some(libc::ENOSPC) => Ok(Some("ENOSPC")),
            Some(
                libc::EACCES | libc::EEXIST | libc::ELOOP | libc::ENAMETOOLONG | libc::ENOENT | libc::ENOTDIR | libc::EPERM | libc::EROFS,
            ) => Ok(None),
            _ => Err(error),
        },
    }
}

pub fn usable_host_root() -> Result<PathBuf, String> {
    if !crate::config::growthbook_gate("bot_protected_tengu_tidy_meteor") {
        return Ok(base());
    }
    let host = host_root()?;
    let stopped = create_host_root(&host).map_err(|error| error.to_string())?;
    match verify(&host) {
        Ok(()) => Ok(host),
        Err(_) => Err(stopped.map(str::to_string).unwrap_or_else(|| {
            format!(
                "Folder {} in your temp folder can't be used. Remove it, or restart with CLAUDE_CODE_TMPDIR set to a folder only you can write.",
                host.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default()
            )
        })),
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    fn scratch() -> PathBuf {
        let path = crate::platform::canonicalize(&std::env::temp_dir()).unwrap().join(format!("temp-root-test-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&path).unwrap();
        path
    }

    #[test]
    fn a_planted_symlink_is_refused() {
        let base = scratch();
        let target = base.join("elsewhere");
        fs::create_dir(&target).unwrap();
        let link = base.join("claude-link");
        symlink(&target, &link).unwrap();
        let error = verify(&link).unwrap_err();
        assert!(error.starts_with(&format!("Temp directory {} is not a directory (may be an attacker-planted symlink). Refusing to use it.", link.display())), "{error}");
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn a_regular_file_is_refused_and_a_loose_mode_is_closed() {
        let base = scratch();
        let file = base.join("file");
        fs::write(&file, b"x").unwrap();
        assert!(verify(&file).unwrap_err().contains("is not a directory"));
        let loose = base.join("loose");
        fs::create_dir(&loose).unwrap();
        fs::set_permissions(&loose, fs::Permissions::from_mode(0o755)).unwrap();
        verify(&loose).unwrap();
        assert_eq!(fs::metadata(&loose).unwrap().mode() & 0o777, 0o700);
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn an_unreadable_directory_of_ours_says_to_restore_its_mode() {
        let base = scratch();
        let dir = base.join("closed");
        fs::create_dir(&dir).unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o000)).unwrap();
        let error = verify(&dir);
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
        if uid() != 0 {
            assert!(error.unwrap_err().contains("is not readable (its mode may have been altered"));
        }
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn the_host_root_is_made_private_and_a_missing_parent_is_left_to_the_check() {
        let base = scratch();
        let host = base.join("claude-host-1");
        assert_eq!(create_host_root(&host).unwrap(), None);
        assert_eq!(fs::metadata(&host).unwrap().mode() & 0o777, 0o700);
        assert_eq!(create_host_root(&host).unwrap(), None, "an existing folder is not an error here");
        assert_eq!(create_host_root(&base.join("missing/claude-host-1")).unwrap(), None);
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn the_root_path_names_the_user_under_the_base() {
        assert_eq!(root_path(), base().join(format!("claude-{}", uid())));
    }
}
