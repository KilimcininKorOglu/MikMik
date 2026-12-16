use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde_json::{json, Value};
use uuid::Uuid;

use crate::platform::OpenOptionsExt;

fn safety_directory(path: &Path) -> Result<PathBuf> {
    let dir = path.parent().context("Session transcript has no directory")?;
    let meta = std::fs::symlink_metadata(dir).with_context(|| format!("Could not open session safety directory {}", dir.display()))?;
    if !meta.is_dir() {
        anyhow::bail!("Could not open session safety directory {}", dir.display());
    }
    Ok(dir.to_path_buf())
}

fn transcript_id(path: &Path) -> Result<String> {
    Ok(path.file_stem().and_then(|name| name.to_str()).context("Invalid session transcript name")?.to_ascii_lowercase())
}

fn open_safety_file(dir: &Path, name: &str, options: &mut std::fs::OpenOptions) -> Result<std::fs::File> {
    let file = options.custom_flags(crate::platform::O_NOFOLLOW).open(dir.join(name)).context("Could not open session safety file")?;
    if !file.metadata()?.is_file() {
        anyhow::bail!("Session safety file is not a protected, uniquely linked file owned by the current user");
    }
    Ok(file)
}

fn read_only() -> std::fs::OpenOptions {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    options
}

fn identity(file: &std::fs::File) -> Result<(u64, u64)> {
    Ok(crate::platform::file_identity(file)?)
}

pub(super) struct SessionLockInner {
    file: std::fs::File,
    dir: PathBuf,
    name: String,
    created: bool,
    released: std::sync::atomic::AtomicBool,
}

impl SessionLockInner {
    fn unlink(&self) {
        if self.created && !self.released.swap(true, std::sync::atomic::Ordering::SeqCst) {
            let _ = std::fs::remove_file(self.dir.join(&self.name));
        }
    }
}

impl Drop for SessionLockInner {
    fn drop(&mut self) {
        self.unlink();
        let _ = self.file.unlock();
    }
}

static HELD_LOCKS: std::sync::Mutex<Vec<std::sync::Weak<SessionLockInner>>> = std::sync::Mutex::new(Vec::new());

pub(super) fn release_session_locks() {
    if let Ok(mut held) = HELD_LOCKS.lock() {
        for lock in held.drain(..).filter_map(|lock| lock.upgrade()) {
            lock.unlink();
        }
    }
}

#[derive(Clone)]
pub struct SessionLock(std::sync::Arc<SessionLockInner>);

pub fn lock_session(path: &Path) -> Result<SessionLock> {
    let dir = safety_directory(path)?;
    let name = format!(".session-lock-{}", transcript_id(path)?);
    loop {
        let created = matches!(std::fs::symlink_metadata(dir.join(&name)), Err(error) if error.kind() == std::io::ErrorKind::NotFound);
        let mut options = std::fs::OpenOptions::new();
        options.read(true).write(true).create(true);
        let lock = open_safety_file(&dir, &name, &mut options)?;
        match lock.try_lock() {
            Ok(()) => {}
            Err(std::fs::TryLockError::WouldBlock) => {
                return Err(std::io::Error::from(std::io::ErrorKind::WouldBlock)).context("Session is already open");
            }
            Err(std::fs::TryLockError::Error(error)) => return Err(error).context("Session is already open"),
        }
        // The previous owner unlinks the file before releasing it.
        let held = identity(&lock)?;
        let current = match open_safety_file(&dir, &name, &mut read_only()) {
            Ok(current) => identity(&current)?,
            Err(error) if error.downcast_ref::<std::io::Error>().is_some_and(|error| error.kind() == std::io::ErrorKind::NotFound) => continue,
            Err(error) => return Err(error).context("Could not check session lock"),
        };
        if current != held {
            continue;
        }
        let lock = std::sync::Arc::new(SessionLockInner { file: lock, dir, name, created, released: false.into() });
        lock.unlink();
        if let Ok(mut held) = HELD_LOCKS.lock() {
            held.retain(|lock| lock.strong_count() > 0);
            held.push(std::sync::Arc::downgrade(&lock));
        }
        return Ok(SessionLock(lock));
    }
}

pub(super) fn clone_session_lock(path: &Path, held: &SessionLock) -> Result<SessionLock> {
    let dir = safety_directory(path)?;
    if let Ok(current) = open_safety_file(&dir, &held.0.name, &mut read_only()) {
        if identity(&current)? != identity(&held.0.file)? {
            anyhow::bail!("Held session lock does not match the transcript");
        }
    }
    Ok(held.clone())
}

fn audit_name(path: &Path) -> Result<String> {
    Ok(format!(".session-audit-{}", transcript_id(path)?))
}

pub(super) fn append_safety_audit(path: &Path, data: Value) -> Result<String> {
    let _clock = super::DurabilityClock::start();
    let dir = safety_directory(path)?;
    let mut options = std::fs::OpenOptions::new();
    options.append(true).create(true);
    let mut file = open_safety_file(&dir, &audit_name(path)?, &mut options)?;
    let id = Uuid::new_v4().to_string();
    writeln!(file, "{}", json!({"id": id, "data": data}))?;
    file.sync_all()?;
    Ok(id)
}

pub(super) fn append_authorization_audit(path: &Path, data: Value) -> Result<String> {
    append_safety_audit(path, data)
}

pub(super) fn read_safety_audit(path: &Path) -> Result<std::collections::HashMap<String, Value>> {
    use std::io::Read;
    let dir = safety_directory(path)?;
    let mut file = open_safety_file(&dir, &audit_name(path)?, &mut read_only())?;
    let mut text = String::new();
    file.read_to_string(&mut text)?;
    let mut entries = std::collections::HashMap::new();
    for line in text.lines() {
        let record: Value = serde_json::from_str(line).context("Malformed session safety audit")?;
        let id = record.get("id").and_then(Value::as_str).context("Safety audit entry has no id")?;
        let data = record.get("data").context("Safety audit entry has no data")?;
        if entries.insert(id.to_string(), data.clone()).is_some() {
            anyhow::bail!("Duplicate session safety audit entry");
        }
    }
    Ok(entries)
}

pub struct SafetyGuard {
    dir: PathBuf,
    marker: std::fs::File,
    name: String,
}

struct OpenDecision {
    owner: u64,
    dir: PathBuf,
    name: String,
    marker: (u64, u64),
}

static OPEN_DECISIONS: std::sync::Mutex<Vec<OpenDecision>> = std::sync::Mutex::new(Vec::new());

impl Drop for SafetyGuard {
    fn drop(&mut self) {
        if super::POLLING_OWNER.with(|owner| owner.get()).is_some() {
            OPEN_DECISIONS.lock().unwrap_or_else(|error| error.into_inner()).retain(|open| open.name != self.name);
        }
    }
}

impl SafetyGuard {
    pub fn begin(path: &Path) -> Result<Self> {
        Self::begin_syncing(path, None)
    }

    pub(crate) fn begin_syncing(path: &Path, also: Option<&std::fs::File>) -> Result<Self> {
        let _clock = super::DurabilityClock::start();
        let dir = safety_directory(path)?;
        let name = format!(".safety-{}-{}", transcript_id(path)?, Uuid::new_v4());
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        let mut marker = open_safety_file(&dir, &name, &mut options)?;
        marker.write_all(b"pending safety decision\n")?;
        marker.sync_all()?;
        if let Some(also) = also {
            also.sync_all()?;
        }
        let owner = super::POLLING_OWNER.with(|owner| owner.get());
        if let (Some(owner), Ok(marker_id)) = (owner, identity(&marker)) {
            OPEN_DECISIONS.lock().unwrap_or_else(|error| error.into_inner()).push(OpenDecision { owner, dir: dir.clone(), name: name.clone(), marker: marker_id });
        }
        Ok(Self { dir, marker, name })
    }

    pub fn finish(self) -> Result<()> {
        let _clock = super::DurabilityClock::start();
        OPEN_DECISIONS.lock().unwrap_or_else(|error| error.into_inner()).retain(|open| open.name != self.name);
        let existing = open_safety_file(&self.dir, &self.name, &mut read_only())?;
        if identity(&self.marker)? != identity(&existing)? {
            anyhow::bail!("Session safety marker changed before completion");
        }
        drop(existing);
        std::fs::remove_file(self.dir.join(&self.name)).context("Could not remove completed safety marker")?;
        Ok(())
    }

    /// Windows commits before the call runs.
    pub fn finish_deferred(self) -> Result<()> {
        self.finish()
    }
}

pub fn settle_abandoned_safety_decisions(owner: u64, cancelled: bool) -> Result<usize> {
    let mut open = OPEN_DECISIONS.lock().unwrap_or_else(|error| error.into_inner());
    let (abandoned, live): (Vec<OpenDecision>, Vec<OpenDecision>) = std::mem::take(&mut *open).into_iter().partition(|decision| decision.owner == owner);
    *open = live;
    drop(open);
    if !cancelled {
        return Ok(0);
    }
    let count = abandoned.len();
    for decision in abandoned {
        let existing = open_safety_file(&decision.dir, &decision.name, &mut read_only())?;
        if identity(&existing)? != decision.marker {
            anyhow::bail!("Session safety marker changed before it was settled");
        }
        drop(existing);
        std::fs::remove_file(decision.dir.join(&decision.name)).context("Could not remove an abandoned safety marker")?;
    }
    Ok(count)
}

pub(super) fn check_safety_markers_except(path: &Path, allowed: Option<&SafetyGuard>) -> Result<()> {
    let Some(dir) = path.parent() else { anyhow::bail!("Session transcript has no directory") };
    // A folder that does not exist yet holds no markers.
    if !dir.exists() {
        return Ok(());
    }
    let dir = safety_directory(path)?;
    let prefix = format!(".safety-{}-", transcript_id(path)?);
    if let Some(guard) = allowed {
        if crate::platform::path_identity(&dir)? != crate::platform::path_identity(&guard.dir)? || !guard.name.starts_with(&prefix) {
            anyhow::bail!("Fork safety marker does not belong to this session");
        }
    }
    let mut found_allowed = false;
    for entry in std::fs::read_dir(&dir).context("Could not scan session safety directory")? {
        let entry = entry.context("Could not scan session safety directory")?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.get(..prefix.len()).is_some_and(|part| part.eq_ignore_ascii_case(&prefix)) {
            match allowed.filter(|guard| name == guard.name) {
                Some(guard) => {
                    let current = identity(&open_safety_file(&dir, &guard.name, &mut read_only())?)?;
                    if current != identity(&guard.marker)? {
                        anyhow::bail!("Fork safety marker changed during initialization");
                    }
                    found_allowed = true;
                }
                None => anyhow::bail!("Session has an unresolved safety decision or incomplete fork initialization"),
            }
        }
    }
    if allowed.is_some() && !found_allowed {
        anyhow::bail!("Fork safety marker disappeared during initialization");
    }
    Ok(())
}
