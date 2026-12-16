use super::{list_of, resolve, source_path};
use serde_json::Value;
use std::ffi::CString;
use std::fs::File;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

const LIST: &str = ".claude/state/runner-folders";

pub(crate) fn record(home: &Path, base: &Path) -> io::Result<()> {
    let mut dir = File::options().read(true).custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW).open(home)?;
    for name in [c".claude", c"state", c"runner-folders"] {
        let fd = dir.as_raw_fd();
        if unsafe { libc::mkdirat(fd, name.as_ptr(), 0o755) } < 0 {
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::AlreadyExists {
                return Err(error);
            }
        }
        let next = unsafe { libc::openat(fd, name.as_ptr(), libc::O_RDONLY | libc::O_CLOEXEC | libc::O_DIRECTORY | libc::O_NOFOLLOW) };
        if next < 0 {
            return Err(io::Error::last_os_error());
        }
        dir = unsafe { File::from_raw_fd(next) };
    }
    let name = CString::new(super::proxy::encode_uri_component(&base.to_string_lossy())).unwrap();
    let flags = libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CREAT | libc::O_WRONLY;
    let file = unsafe { libc::openat(dir.as_raw_fd(), name.as_ptr(), flags, 0o600 as libc::c_int) };
    if file < 0 {
        return Err(io::Error::last_os_error());
    }
    drop(unsafe { File::from_raw_fd(file) });
    Ok(())
}

pub(super) fn grants(tiers: &[(String, Value)]) -> Vec<PathBuf> {
    tiers.iter().filter(|(source, _)| matches!(source.as_str(), "policySettings" | "userSettings"))
        .flat_map(|(source, settings)| list_of(settings.pointer("/sandbox/filesystem/allowWrite")).into_iter()
            .filter(|entry| !super::read_fence::has_glob(entry))
            .map(move |entry| resolve(&source_path(&entry, source, false))))
        .collect()
}

pub(super) fn denied(home: &Path, launch: &Path, allowed: &[PathBuf], extra: Option<String>) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Some(extra) = extra {
        out.extend(std::env::split_paths(&extra).filter(|path| path.is_absolute()));
    }
    let Ok(entries) = std::fs::read_dir(home.join(LIST)) else { return out };
    let launch = resolve(launch);
    for entry in entries.flatten() {
        let Ok(base) = crate::mcp::policy::decode_uri_component(&entry.file_name().to_string_lossy()) else { continue };
        let base = Path::new(&base);
        if !base.is_absolute() { continue; }
        let root = resolve(base);
        if !launch.starts_with(&root) && !allowed.iter().any(|grant| root.starts_with(grant)) {
            out.push(root);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn only_starting_inside_or_a_user_or_managed_grant_opens_a_runner_base() {
        let home = crate::util::test_kit::scratch("runner-base");
        let base = home.join("runner space");
        std::fs::create_dir(&base).unwrap();
        record(&home, &base).unwrap();
        assert!(denied(&home, &base, &[], None).is_empty());
        let rule = json!({"sandbox":{"filesystem":{"allowWrite":[base]}}});
        for source in ["projectSettings", "localSettings", "flagSettings", "userSettings", "policySettings"] {
            let allowed = grants(&[(source.into(), rule.clone())]);
            let paths = denied(&home, &home, &allowed, None);
            assert_eq!(paths.contains(&resolve(&base)), !matches!(source, "userSettings" | "policySettings"));
        }
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn a_link_cannot_redirect_a_runner_marker() {
        let home = crate::util::test_kit::scratch("runner-link");
        std::os::unix::fs::symlink(&home, home.join(".claude")).unwrap();
        assert!(record(&home, &home).is_err());
        assert!(!home.join("state").exists());
        std::fs::remove_dir_all(home).unwrap();
    }
}
