use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use super::io_message_for;

static WHOLE_SECONDS: OnceLock<bool> = OnceLock::new();
static HELD: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());
static AT_EXIT: std::sync::Once = std::sync::Once::new();

extern "C" fn remove_held() {
    if let Ok(held) = HELD.try_lock() {
        for path in held.iter() {
            let _ = std::fs::remove_dir(path);
        }
    }
}

fn now_ms() -> i128 {
    chrono::Utc::now().timestamp_millis() as i128
}

fn mtime_ms(path: &Path) -> std::io::Result<i128> {
    let modified = std::fs::metadata(path)?.modified()?;
    Ok(match modified.duration_since(std::time::UNIX_EPOCH) {
        Ok(since) => since.as_millis() as i128,
        Err(before) => -(before.duration().as_millis() as i128),
    })
}

#[cfg(unix)]
fn set_mtime(path: &Path, ms: i128) -> std::io::Result<()> {
    use std::os::unix::ffi::OsStrExt;
    let path = std::ffi::CString::new(path.as_os_str().as_bytes()).map_err(std::io::Error::other)?;
    let time = libc::timeval { tv_sec: ms.div_euclid(1000) as libc::time_t, tv_usec: (ms.rem_euclid(1000) * 1000) as libc::suseconds_t };
    let times = [time, time];
    // SAFETY: `path` is a NUL-terminated string and `times` holds two timevals.
    if unsafe { libc::utimes(path.as_ptr(), times.as_ptr()) } == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

#[cfg(windows)]
fn set_mtime(path: &Path, ms: i128) -> std::io::Result<()> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::{FILE_FLAG_BACKUP_SEMANTICS, FILE_WRITE_ATTRIBUTES};
    let offset = std::time::Duration::from_millis(ms.unsigned_abs() as u64);
    let time = if ms >= 0 { std::time::UNIX_EPOCH + offset } else { std::time::UNIX_EPOCH - offset };
    let file = std::fs::OpenOptions::new().access_mode(FILE_WRITE_ATTRIBUTES).custom_flags(FILE_FLAG_BACKUP_SEMANTICS).open(path)?;
    file.set_times(std::fs::FileTimes::new().set_accessed(time).set_modified(time))
}

fn fresh_mtime() -> i128 {
    let now = now_ms();
    if WHOLE_SECONDS.get() == Some(&true) {
        (now + 999).div_euclid(1000) * 1000
    } else {
        now
    }
}

fn probe(lock: &Path) -> Result<i128, String> {
    if WHOLE_SECONDS.get().is_none() {
        let target = (now_ms() + 999).div_euclid(1000) * 1000 + 5;
        set_mtime(lock, target).map_err(|error| io_message_for(&error, "utime", lock))?;
        let written = mtime_ms(lock).map_err(|error| io_message_for(&error, "stat", lock))?;
        let _ = WHOLE_SECONDS.set(written % 1000 == 0);
        return Ok(written);
    }
    mtime_ms(lock).map_err(|error| io_message_for(&error, "stat", lock))
}

pub(super) struct Options {
    pub(super) stale: Duration,
    pub(super) update: Duration,
    pub(super) on_compromised: fn(&str),
}

pub(super) enum Acquire {
    Held(Lock),
    Busy,
    Unavailable(String),
}

struct State {
    mtime: i128,
    last_update: i128,
    released: bool,
}

pub(super) struct Lock {
    path: PathBuf,
    state: Arc<Mutex<State>>,
    refresher: Option<tokio::task::JoinHandle<()>>,
    open: bool,
}

pub(super) fn try_lock(file: &Path, options: Options) -> Acquire {
    let real = match crate::platform::canonicalize(file) {
        Ok(real) => real,
        Err(error) => return Acquire::Unavailable(io_message_for(&error, "realpath", file)),
    };
    let path = PathBuf::from(format!("{}.lock", real.display()));
    match acquire(&path, options.stale, true) {
        Ok(Some(mtime)) => Acquire::Held(Lock::hold(path, mtime, options)),
        Ok(None) => Acquire::Busy,
        Err(reason) => Acquire::Unavailable(reason),
    }
}

fn acquire(path: &Path, stale: Duration, may_take_over: bool) -> Result<Option<i128>, String> {
    match std::fs::create_dir(path) {
        Ok(()) => probe(path).map(Some).inspect_err(|_| {
            let _ = std::fs::remove_dir(path);
        }),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            if !may_take_over {
                return Ok(None);
            }
            let mtime = match mtime_ms(path) {
                Ok(mtime) => mtime,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => return acquire(path, stale, false),
                Err(error) => return Err(io_message_for(&error, "stat", path)),
            };
            if mtime >= now_ms() - stale.as_millis() as i128 {
                return Ok(None);
            }
            match std::fs::remove_dir(path) {
                Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(io_message_for(&error, "rmdir", path)),
                _ => acquire(path, stale, false),
            }
        }
        Err(error) => Err(io_message_for(&error, "mkdir", path)),
    }
}

impl Lock {
    fn hold(path: PathBuf, mtime: i128, options: Options) -> Lock {
        AT_EXIT.call_once(|| {
            // SAFETY: `remove_held` is an `extern "C"` function that does not unwind.
            unsafe { libc::atexit(remove_held) };
        });
        HELD.lock().unwrap_or_else(|error| error.into_inner()).push(path.clone());
        let state = Arc::new(Mutex::new(State { mtime, last_update: now_ms(), released: false }));
        let refresher = tokio::runtime::Handle::try_current()
            .ok()
            .map(|runtime| runtime.spawn(keep_fresh(path.clone(), state.clone(), options)));
        Lock { path, state, refresher, open: true }
    }

    fn forget(&self) {
        HELD.lock().unwrap_or_else(|error| error.into_inner()).retain(|held| held != &self.path);
    }

    pub(super) fn release(mut self) -> Result<(), String> {
        self.release_now()
    }

    fn release_now(&mut self) -> Result<(), String> {
        self.open = false;
        if let Some(refresher) = self.refresher.take() {
            refresher.abort();
        }
        self.forget();
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        if state.released {
            return Err("Error: Lock is already released".to_string());
        }
        state.released = true;
        match std::fs::remove_dir(&self.path) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(format!("Error: {}", io_message_for(&error, "rmdir", &self.path))),
            _ => Ok(()),
        }
    }
}

impl Drop for Lock {
    fn drop(&mut self) {
        if self.open {
            let _ = self.release_now();
        }
    }
}

async fn keep_fresh(path: PathBuf, state: Arc<Mutex<State>>, options: Options) {
    let stale = options.stale.as_millis() as i128;
    let compromise = |reason: String| {
        state.lock().unwrap_or_else(|error| error.into_inner()).released = true;
        (options.on_compromised)(&reason);
    };
    let mut delay = options.update;
    loop {
        tokio::time::sleep(delay).await;
        let (known, last_update) = {
            let state = state.lock().unwrap_or_else(|error| error.into_inner());
            if state.released {
                return;
            }
            (state.mtime, state.last_update)
        };
        match mtime_ms(&path) {
            Err(error) => {
                if error.kind() == std::io::ErrorKind::NotFound || last_update + stale < now_ms() {
                    return compromise(format!("Error: {}", io_message_for(&error, "stat", &path)));
                }
                delay = Duration::from_secs(1);
                continue;
            }
            Ok(mtime) if mtime != known => return compromise("Error: Unable to update lock within the stale threshold".to_string()),
            Ok(_) => {}
        }
        let next = fresh_mtime();
        let written = set_mtime(&path, next);
        let mut held = state.lock().unwrap_or_else(|error| error.into_inner());
        if held.released {
            return;
        }
        match written {
            Err(error) => {
                if error.kind() == std::io::ErrorKind::NotFound || held.last_update + stale < now_ms() {
                    drop(held);
                    return compromise(format!("Error: {}", io_message_for(&error, "utime", &path)));
                }
                delay = Duration::from_secs(1);
            }
            Ok(()) => {
                held.mtime = next;
                held.last_update = now_ms();
                delay = options.update;
            }
        }
    }
}
