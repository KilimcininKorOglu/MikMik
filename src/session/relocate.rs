use std::io;
use std::path::Path;

use anyhow::{ensure, Context, Result};

use super::{check_safety_markers, ensure_session_dir, lock_session, writer_health_moved, Session, OPENED_TRANSCRIPTS};
use crate::{config, platform};

impl Session {
    pub(crate) fn change_project(&mut self, cwd: &Path) -> Result<()> {
        if self.is_sidechain() {
            return Ok(());
        }
        let target = config::project_dir(cwd).join(format!("{}.jsonl", self.id));
        let result = self.move_transcript(&target);
        self.cwd = cwd.to_path_buf();
        self.branch = config::git_branch(cwd).unwrap_or_else(|| "HEAD".to_string());
        self.relocated_cwd = Some(cwd.display().to_string());
        if self.file.is_some() {
            self.record_relocated(cwd);
        }
        result
    }

    pub(super) fn move_transcript(&mut self, target: &Path) -> Result<()> {
        if self.path == target {
            return Ok(());
        }
        ensure!(!self.io_failed && !self.purged() && self.fork_guard.is_none(), "Session transcript is not movable");
        let dir = target.parent().context("Missing destination project directory")?;
        ensure_session_dir(dir)?;
        if self._safety_lock.is_none() {
            ensure_session_dir(self.path.parent().context("Missing source project directory")?)?;
            self._safety_lock = Some(lock_session(&self.path)?);
        }
        let lock = lock_session(target)?;
        check_safety_markers(target)?;
        check_safety_markers(&self.path)?;
        if let Some(file) = &self.file {
            ensure!(platform::file_identity(file)? == platform::link_identity(&self.path)?, "Session transcript was replaced");
        }
        let audit = format!(".session-audit-{}", self.id.to_ascii_lowercase());
        let records = |path: &Path| super::safety_records_dir(path).map(|dir| dir.join(&audit)).context("Missing project directory");
        // The session's folder, its safety audit, one an earlier build left
        // beside the transcript, and the transcript itself, last.
        let mut paths = vec![(self.path.with_extension(""), target.with_extension("")), (records(&self.path)?, records(target)?)];
        if paths[1].0 != self.path.with_file_name(&audit) {
            paths.push((self.path.with_file_name(&audit), target.with_file_name(&audit)));
        }
        paths.push((self.path.clone(), target.to_path_buf()));
        let last = paths.len() - 1;
        let mut present = vec![false; paths.len()];
        for (i, (from, to)) in paths.iter().enumerate() {
            match std::fs::symlink_metadata(to) {
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
                Ok(_) => anyhow::bail!("Destination already contains this session"),
            }
            match std::fs::symlink_metadata(from) {
                Ok(meta) => {
                    ensure!(if i == 0 { meta.is_dir() } else { meta.is_file() }, "Unexpected session entry at {}", from.display());
                    present[i] = true;
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
        }
        ensure!(present[last] == self.file.is_some(), "Session transcript changed before the move");
        // Move the transcript last, while both locks are held. Never overwrite a
        // destination that appeared since the preflight, even during rollback.
        for (i, (from, to)) in paths.iter().enumerate() {
            if !present[i] {
                continue;
            }
            if let Err(error) = rename_exclusive(from, to) {
                for (j, (old, new)) in paths[..i].iter().enumerate().rev() {
                    if present[j] {
                        rename_exclusive(new, old).with_context(|| format!("Could not restore {} after {error}", old.display()))?;
                    }
                }
                return Err(error.into());
            }
        }
        let mut opened = OPENED_TRANSCRIPTS.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = opened.iter_mut().find(|entry| entry.path == self.path) {
            entry.path = target.to_path_buf();
        }
        drop(opened);
        writer_health_moved(Some(&self.path), target);
        self.record.set_transcript_path(target);
        self.path = target.to_path_buf();
        self._safety_lock = Some(lock);
        Ok(())
    }
}

#[cfg(any(target_vendor = "apple", target_os = "linux"))]
fn rename_exclusive(from: &Path, to: &Path) -> io::Result<()> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    let from = CString::new(from.as_os_str().as_bytes())?;
    let to = CString::new(to.as_os_str().as_bytes())?;
    // SAFETY: both paths are NUL-terminated and live through the rename.
    let result = unsafe {
        #[cfg(target_vendor = "apple")]
        { libc::renamex_np(from.as_ptr(), to.as_ptr(), libc::RENAME_EXCL) }
        // The raw syscall: musl's libc (the musl builds link Zig's) has no renameat2 wrapper.
        #[cfg(target_os = "linux")]
        { libc::syscall(libc::SYS_renameat2, libc::AT_FDCWD, from.as_ptr(), libc::AT_FDCWD, to.as_ptr(), libc::RENAME_NOREPLACE) }
    };
    if result == 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
}

#[cfg(windows)]
fn rename_exclusive(from: &Path, to: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    let wide = |p: &Path| p.as_os_str().encode_wide().chain([0]).collect::<Vec<_>>();
    let (from, to) = (wide(from), wide(to));
    // SAFETY: MoveFileW borrows the two terminated paths for this call only.
    if unsafe { windows_sys::Win32::Storage::FileSystem::MoveFileW(from.as_ptr(), to.as_ptr()) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(not(any(target_vendor = "apple", target_os = "linux", windows)))]
fn rename_exclusive(_: &Path, _: &Path) -> io::Result<()> {
    Err(io::ErrorKind::Unsupported.into())
}
