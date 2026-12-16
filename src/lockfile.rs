use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, SystemTime};

#[derive(Debug)]
pub struct Locked {
    pub path: PathBuf,
}

impl std::fmt::Display for Locked {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Lock file is already being held ({})", self.path.display())
    }
}

impl std::error::Error for Locked {}

#[derive(Clone, Debug)]
pub struct Options {
    pub stale: Duration,
    pub update: Option<Duration>,
    pub retries: u32,
    pub min_timeout: Duration,
    pub max_timeout: Duration,
    pub lockfile_path: Option<PathBuf>,
}

impl Default for Options {
    fn default() -> Self {
        Options {
            stale: Duration::from_secs(10),
            update: None,
            retries: 0,
            min_timeout: Duration::from_secs(1),
            max_timeout: Duration::MAX,
            lockfile_path: None,
        }
    }
}

impl Options {
    pub fn storage_write() -> Options {
        Options {
            stale: Duration::from_millis(15_000),
            retries: 10,
            min_timeout: Duration::from_millis(100),
            max_timeout: Duration::from_millis(1000),
            ..Options::default()
        }
    }

    pub fn oauth_refresh(lockfile: PathBuf) -> Options {
        Options { stale: Duration::from_millis(60_000), update: Some(Duration::from_millis(5000)), lockfile_path: Some(lockfile), ..Options::default() }
    }

    fn lockfile_for(&self, file: &Path) -> PathBuf {
        self.lockfile_path.clone().unwrap_or_else(|| {
            let mut name = file.as_os_str().to_owned();
            name.push(".lock");
            PathBuf::from(name)
        })
    }

    fn delay(&self, attempt: u32) -> Duration {
        let scaled = self.min_timeout.saturating_mul(1u32.checked_shl(attempt).unwrap_or(u32::MAX));
        scaled.min(self.max_timeout)
    }
}

pub struct DirLock {
    path: PathBuf,
    stop: Arc<(Mutex<bool>, Condvar)>,
    released: bool,
}

impl DirLock {
    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn release(mut self) -> io::Result<()> {
        self.release_inner()
    }

    fn release_inner(&mut self) -> io::Result<()> {
        if self.released {
            return Ok(());
        }
        self.released = true;
        let (flag, wake) = &*self.stop;
        if let Ok(mut stopped) = flag.lock() {
            *stopped = true;
        }
        wake.notify_all();
        std::fs::remove_dir(&self.path)
    }
}

impl Drop for DirLock {
    fn drop(&mut self) {
        let _ = self.release_inner();
    }
}

fn is_stale(path: &Path, stale: Duration) -> io::Result<bool> {
    let modified = std::fs::metadata(path)?.modified()?;
    Ok(SystemTime::now().duration_since(modified).map_or(false, |age| age > stale))
}

fn acquire_once(lockfile: &Path, stale: Duration) -> Result<(), io::Error> {
    loop {
        match std::fs::create_dir(lockfile) {
            Ok(()) => return Ok(()),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
        match is_stale(lockfile, stale) {
            Ok(false) => return Err(io::Error::new(io::ErrorKind::WouldBlock, Locked { path: lockfile.to_path_buf() })),
            Ok(true) => match std::fs::remove_dir(lockfile) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            },
            // The holder released between the make and the stat: make it again.
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
}

pub fn lock(file: &Path, options: &Options) -> io::Result<DirLock> {
    let lockfile = options.lockfile_for(file);
    if options.stale < Duration::from_secs(2) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "options.stale must be at least 2000"));
    }
    let update = options.update.unwrap_or(options.stale / 2).clamp(Duration::from_secs(1), options.stale / 2);
    let mut attempt = 0;
    loop {
        match acquire_once(&lockfile, options.stale) {
            Ok(()) => break,
            Err(error) if error.kind() == io::ErrorKind::WouldBlock && attempt < options.retries => {
                std::thread::sleep(options.delay(attempt));
                attempt += 1;
            }
            Err(error) => return Err(error),
        }
    }
    let stop = Arc::new((Mutex::new(false), Condvar::new()));
    let keeper = stop.clone();
    let touched = lockfile.clone();
    std::thread::spawn(move || {
        let (flag, wake) = &*keeper;
        let mut stopped = flag.lock().unwrap_or_else(|poison| poison.into_inner());
        loop {
            let (guard, timeout) = wake.wait_timeout(stopped, update).unwrap_or_else(|poison| poison.into_inner());
            stopped = guard;
            if *stopped {
                return;
            }
            if timeout.timed_out() {
                let now = SystemTime::now();
                let _ = crate::platform::open_for_times(&touched).and_then(|dir| dir.set_modified(now));
            }
        }
    });
    Ok(DirLock { path: lockfile, stop, released: false })
}

pub fn is_locked(error: &io::Error) -> bool {
    error.get_ref().is_some_and(|inner| inner.is::<Locked>())
}

pub const UPDATE_LOCK_STALE: Duration = Duration::from_millis(300_000);

pub fn update_lock_path() -> PathBuf {
    crate::config::config_dir().join(".update.lock")
}

pub fn update_lock() -> bool {
    update_lock_at(&update_lock_path(), std::process::id())
}

fn update_lock_at(path: &Path, pid: u32) -> bool {
    use std::io::Write;
    if let Ok(metadata) = std::fs::metadata(path) {
        let fresh = |metadata: &std::fs::Metadata| {
            metadata.modified().ok().and_then(|modified| SystemTime::now().duration_since(modified).ok()).map_or(true, |age| age < UPDATE_LOCK_STALE)
        };
        if fresh(&metadata) {
            return false;
        }
        match std::fs::metadata(path) {
            Ok(again) if fresh(&again) => return false,
            Ok(_) => {
                if let Err(error) = std::fs::remove_file(path) {
                    if error.kind() != io::ErrorKind::NotFound {
                        return false;
                    }
                }
            }
            Err(_) => {}
        }
    }
    let make = || std::fs::OpenOptions::new().write(true).create_new(true).open(path).and_then(|mut file| file.write_all(pid.to_string().as_bytes()));
    match make() {
        Ok(()) => true,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            let _ = path.parent().map(std::fs::create_dir_all);
            make().is_ok()
        }
        Err(_) => false,
    }
}

pub fn update_unlock() {
    update_unlock_at(&update_lock_path(), std::process::id());
}

fn update_unlock_at(path: &Path, pid: u32) {
    if std::fs::read_to_string(path).is_ok_and(|held| held == pid.to_string()) {
        let _ = std::fs::remove_file(path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::util::test_kit::scratch;

    #[test]
    fn a_held_lock_blocks_a_second_and_release_frees_it() {
        let dir = scratch("lockfile");
        let file = dir.join(".storage-write");
        let first = lock(&file, &Options::default()).unwrap();
        assert_eq!(first.path(), dir.join(".storage-write.lock"));
        assert!(first.path().is_dir());
        let error = lock(&file, &Options::default()).err().unwrap();
        assert!(is_locked(&error), "{error}");
        first.release().unwrap();
        assert!(!dir.join(".storage-write.lock").exists());
        drop(lock(&file, &Options::default()).unwrap());
    }

    #[test]
    fn a_stale_lock_directory_is_taken_over() {
        let dir = scratch("lockfile");
        let file = dir.join(".storage-write");
        let held = dir.join(".storage-write.lock");
        std::fs::create_dir(&held).unwrap();
        let old = SystemTime::now() - Duration::from_secs(20);
        crate::platform::open_for_times(&held).unwrap().set_modified(old).unwrap();
        let taken = lock(&file, &Options::storage_write()).unwrap();
        drop(taken);
        std::fs::create_dir(&held).unwrap();
        crate::platform::open_for_times(&held).unwrap().set_modified(SystemTime::now() - Duration::from_secs(5)).unwrap();
        let mut quick = Options::storage_write();
        quick.retries = 0;
        assert!(is_locked(&lock(&file, &quick).err().unwrap()));
    }

    #[test]
    fn retry_delays_double_up_to_the_cap() {
        let options = Options::storage_write();
        let delays: Vec<u128> = (0..6).map(|attempt| options.delay(attempt).as_millis()).collect();
        assert_eq!(delays, [100, 200, 400, 800, 1000, 1000]);
    }

    #[test]
    fn oauth_refresh_uses_its_own_lock_directory() {
        let dir = scratch("lockfile");
        let options = Options::oauth_refresh(dir.join(".oauth_refresh.lock"));
        let held = lock(&dir, &options).unwrap();
        assert_eq!(held.path(), dir.join(".oauth_refresh.lock"));
        assert_eq!(options.stale, Duration::from_millis(60_000));
    }

    #[test]
    fn update_lock_is_a_pid_file_honoured_for_five_minutes() {
        let dir = scratch("lockfile");
        let path = dir.join(".update.lock");
        assert!(update_lock_at(&path, 4242));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "4242");
        assert!(!update_lock_at(&path, 4343), "a fresh lock is honoured");
        update_unlock_at(&path, 4343);
        assert!(path.exists());
        std::fs::File::options().write(true).open(&path).unwrap().set_modified(SystemTime::now() - Duration::from_secs(301)).unwrap();
        assert!(update_lock_at(&path, 4343), "a lock older than 5 minutes is replaced");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "4343");
        update_unlock_at(&path, 4343);
        assert!(!path.exists());
    }
}
