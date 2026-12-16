use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

const MAX_TARGETS: usize = 256;

pub(crate) const BACKSTOP: Duration = Duration::from_secs(60);

#[derive(Clone)]
pub(crate) struct Notifier(Ring);

#[derive(Clone)]
enum Ring {
    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "android"))]
    Pipe(Arc<std::os::fd::OwnedFd>),
    Cond(Arc<(Mutex<bool>, Condvar)>),
}

impl Notifier {
    pub(crate) fn notify(&self) {
        match &self.0 {
            #[cfg(any(target_os = "macos", target_os = "linux", target_os = "android"))]
            Ring::Pipe(fd) => sys::ring(fd),
            Ring::Cond(pair) => {
                let (flag, cond) = &**pair;
                *flag.lock().unwrap_or_else(|error| error.into_inner()) = true;
                cond.notify_all();
            }
        }
    }
}

pub(crate) struct Waiter {
    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "android"))]
    sys: Option<sys::Sys>,
    cond: Arc<(Mutex<bool>, Condvar)>,
}

impl Waiter {
    pub(crate) fn new() -> Self {
        Waiter {
            #[cfg(any(target_os = "macos", target_os = "linux", target_os = "android"))]
            sys: sys::Sys::new(),
            cond: Arc::new((Mutex::new(false), Condvar::new())),
        }
    }

    pub(crate) fn arm<'a>(&mut self, paths: impl IntoIterator<Item = &'a Path>) -> bool {
        #[cfg(any(target_os = "macos", target_os = "linux", target_os = "android"))]
        if let Some(sys) = self.sys.as_mut() {
            let armed = targets(paths).is_some_and(|targets| sys.arm(&targets));
            if !armed {
                sys.arm(&[]);
            }
            return armed;
        }
        drop(paths);
        false
    }

    pub(crate) fn notifier(&self) -> Notifier {
        #[cfg(any(target_os = "macos", target_os = "linux", target_os = "android"))]
        if let Some(sys) = self.sys.as_ref() {
            return Notifier(Ring::Pipe(sys.ring_end()));
        }
        Notifier(Ring::Cond(self.cond.clone()))
    }

    pub(crate) fn wait_until(&mut self, deadline: Option<Instant>) -> bool {
        let deadline = deadline.unwrap_or_else(|| Instant::now() + BACKSTOP);
        self.wait(deadline.saturating_duration_since(Instant::now()))
    }

    pub(crate) fn wait(&mut self, timeout: Duration) -> bool {
        #[cfg(any(target_os = "macos", target_os = "linux", target_os = "android"))]
        if let Some(sys) = self.sys.as_mut() {
            return sys.wait(timeout);
        }
        let (flag, cond) = &*self.cond;
        let guard = flag.lock().unwrap_or_else(|error| error.into_inner());
        let (mut guard, _) = cond
            .wait_timeout_while(guard, timeout, |rung| !*rung)
            .unwrap_or_else(|error| error.into_inner());
        std::mem::replace(&mut *guard, false)
    }
}

#[cfg_attr(not(any(target_os = "macos", target_os = "linux", target_os = "android")), allow(dead_code))]
fn targets<'a>(paths: impl IntoIterator<Item = &'a Path>) -> Option<Vec<(PathBuf, bool)>> {
    let mut out: Vec<(PathBuf, bool)> = Vec::new();
    let mut push = |path: &Path, dir: bool| {
        if !out.iter().any(|(known, _)| known == path) {
            out.push((path.to_path_buf(), dir));
        }
    };
    for path in paths {
        match std::fs::metadata(path) {
            Ok(meta) => {
                push(path, meta.is_dir());
                if !meta.is_dir() {
                    if let Some(parent) = path.parent().filter(|parent| !parent.as_os_str().is_empty()) {
                        push(parent, true);
                    }
                }
            }
            Err(_) => {
                let ancestor = path.ancestors().skip(1).filter(|dir| !dir.as_os_str().is_empty()).find(|dir| dir.is_dir())?;
                push(ancestor, true);
            }
        }
    }
    (out.len() <= MAX_TARGETS).then_some(out)
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "android"))]
mod sys {
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::time::Duration;

    fn pipe() -> Option<(OwnedFd, OwnedFd)> {
        let mut fds = [0; 2];
        // SAFETY: `fds` has room for the two descriptors pipe(2) writes.
        if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
            return None;
        }
        // SAFETY: pipe(2) just returned these descriptors, owned by nothing else.
        let (read, write) = unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };
        for fd in [&read, &write] {
            set_flags(fd.as_raw_fd());
        }
        Some((read, write))
    }

    fn set_flags(fd: i32) {
        // SAFETY: fcntl(2) on a descriptor this module owns.
        unsafe {
            libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
            let flags = libc::fcntl(fd, libc::F_GETFL);
            if flags >= 0 {
                libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
            }
        }
    }

    pub(super) fn ring(fd: &OwnedFd) {
        let byte = 1u8;
        // SAFETY: a one-byte write from a live buffer; a full pipe (EAGAIN)
        // already holds a ring.
        unsafe {
            libc::write(fd.as_raw_fd(), (&byte as *const u8).cast(), 1);
        }
    }

    fn drain(fd: i32) {
        let mut buf = [0u8; 4096];
        loop {
            // SAFETY: reads into a live buffer of its stated length.
            let got = unsafe { libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) };
            if got <= 0 {
                return;
            }
        }
    }

    fn c_path(path: &std::path::Path) -> Option<std::ffi::CString> {
        use std::os::unix::ffi::OsStrExt;
        std::ffi::CString::new(path.as_os_str().as_bytes()).ok()
    }

    #[cfg(target_os = "macos")]
    pub(super) struct Sys {
        kq: OwnedFd,
        ring_read: OwnedFd,
        ring_write: Arc<OwnedFd>,
        watched: Vec<OwnedFd>,
    }

    #[cfg(target_os = "macos")]
    fn change(fd: i32, filter: i16, fflags: u32) -> libc::kevent {
        libc::kevent {
            ident: fd as libc::uintptr_t,
            filter,
            flags: libc::EV_ADD | libc::EV_CLEAR,
            fflags,
            data: 0,
            udata: std::ptr::null_mut(),
        }
    }

    #[cfg(target_os = "macos")]
    impl Sys {
        pub(super) fn new() -> Option<Self> {
            // SAFETY: kqueue(2) takes no arguments.
            let kq = unsafe { libc::kqueue() };
            if kq < 0 {
                return None;
            }
            // SAFETY: kqueue(2) just returned it.
            let kq = unsafe { OwnedFd::from_raw_fd(kq) };
            // SAFETY: fcntl(2) on the queue this function owns.
            unsafe { libc::fcntl(kq.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) };
            let (ring_read, ring_write) = pipe()?;
            let ring = change(ring_read.as_raw_fd(), libc::EVFILT_READ, 0);
            // SAFETY: one change from a live struct, no events asked back.
            if unsafe { libc::kevent(kq.as_raw_fd(), &ring, 1, std::ptr::null_mut(), 0, std::ptr::null()) } < 0 {
                return None;
            }
            Some(Sys { kq, ring_read, ring_write: Arc::new(ring_write), watched: Vec::new() })
        }

        pub(super) fn ring_end(&self) -> Arc<OwnedFd> {
            self.ring_write.clone()
        }

        pub(super) fn arm(&mut self, targets: &[(PathBuf, bool)]) -> bool {
            self.watched.clear();
            let fflags = libc::NOTE_DELETE
                | libc::NOTE_WRITE
                | libc::NOTE_EXTEND
                | libc::NOTE_ATTRIB
                | libc::NOTE_LINK
                | libc::NOTE_RENAME
                | libc::NOTE_REVOKE;
            for (path, _) in targets {
                let Some(name) = c_path(path) else { return false };
                // SAFETY: a NUL-terminated path; O_EVTONLY opens for events
                // only, O_NONBLOCK keeps a FIFO from blocking the open.
                let fd = unsafe { libc::open(name.as_ptr(), libc::O_EVTONLY | libc::O_NONBLOCK | libc::O_CLOEXEC) };
                if fd < 0 {
                    self.watched.clear();
                    return false;
                }
                // SAFETY: open(2) just returned it.
                let fd = unsafe { OwnedFd::from_raw_fd(fd) };
                let watch = change(fd.as_raw_fd(), libc::EVFILT_VNODE, fflags);
                // SAFETY: one change from a live struct, no events asked back.
                if unsafe { libc::kevent(self.kq.as_raw_fd(), &watch, 1, std::ptr::null_mut(), 0, std::ptr::null()) } < 0 {
                    self.watched.clear();
                    return false;
                }
                self.watched.push(fd);
            }
            true
        }

        pub(super) fn wait(&mut self, timeout: Duration) -> bool {
            let spec = libc::timespec {
                tv_sec: timeout.as_secs().min(i64::MAX as u64) as libc::time_t,
                tv_nsec: timeout.subsec_nanos() as libc::c_long,
            };
            // SAFETY: an all-zero kevent is a valid value to be overwritten.
            let mut events: [libc::kevent; 8] = unsafe { std::mem::zeroed() };
            // SAFETY: no changes; room for `events.len()` events; a live timeout.
            let got = unsafe { libc::kevent(self.kq.as_raw_fd(), std::ptr::null(), 0, events.as_mut_ptr(), events.len() as i32, &spec) };
            if got == 0 {
                return false;
            }
            drain(self.ring_read.as_raw_fd());
            // An interrupted wait (EINTR) counts as a wake: the caller looks.
            true
        }
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    pub(super) struct Sys {
        inotify: OwnedFd,
        ring_read: OwnedFd,
        ring_write: Arc<OwnedFd>,
        watches: Vec<i32>,
        armed_targets: Vec<(PathBuf, bool)>,
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    impl Sys {
        pub(super) fn new() -> Option<Self> {
            // SAFETY: inotify_init1(2) with flags only.
            let fd = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
            if fd < 0 {
                return None;
            }
            // SAFETY: inotify_init1(2) just returned it.
            let inotify = unsafe { OwnedFd::from_raw_fd(fd) };
            let (ring_read, ring_write) = pipe()?;
            Some(Sys { inotify, ring_read, ring_write: Arc::new(ring_write), watches: Vec::new(), armed_targets: Vec::new() })
        }

        pub(super) fn ring_end(&self) -> Arc<OwnedFd> {
            self.ring_write.clone()
        }

        fn clear(&mut self) {
            let had_watches = !self.watches.is_empty();
            for wd in self.watches.drain(..) {
                // SAFETY: removes a watch this queue added; a stale one fails harmlessly.
                unsafe { libc::inotify_rm_watch(self.inotify.as_raw_fd(), wd) };
            }
            self.armed_targets.clear();
            if had_watches {
                // `inotify_rm_watch` queues an `IN_IGNORED` event on the inotify fd;
                // drain those synthetic events now so the next `poll` actually blocks.
                drain(self.inotify.as_raw_fd());
            }
        }

        pub(super) fn arm(&mut self, targets: &[(PathBuf, bool)]) -> bool {
            if !targets.is_empty() && self.armed_targets.as_slice() == targets {
                return true;
            }
            self.clear();
            let own = libc::IN_DELETE_SELF | libc::IN_MOVE_SELF | libc::IN_ATTRIB;
            for (path, dir) in targets {
                let Some(name) = c_path(path) else {
                    self.clear();
                    return false;
                };
                let mask = if *dir {
                    own | libc::IN_CREATE | libc::IN_DELETE | libc::IN_MOVED_FROM | libc::IN_MOVED_TO
                } else {
                    own | libc::IN_MODIFY | libc::IN_CLOSE_WRITE
                };
                // SAFETY: a NUL-terminated path and a valid mask.
                let wd = unsafe { libc::inotify_add_watch(self.inotify.as_raw_fd(), name.as_ptr(), mask) };
                if wd < 0 {
                    self.clear();
                    return false;
                }
                if !self.watches.contains(&wd) {
                    self.watches.push(wd);
                }
            }
            self.armed_targets.clear();
            self.armed_targets.extend_from_slice(targets);
            true
        }

        pub(super) fn wait(&mut self, timeout: Duration) -> bool {
            let mut fds = [
                libc::pollfd { fd: self.inotify.as_raw_fd(), events: libc::POLLIN, revents: 0 },
                libc::pollfd { fd: self.ring_read.as_raw_fd(), events: libc::POLLIN, revents: 0 },
            ];
            let millis = timeout.as_millis().min(i32::MAX as u128) as i32;
            // A sub-millisecond rest still waits a millisecond rather than spin.
            let millis = if millis == 0 && !timeout.is_zero() { 1 } else { millis };
            // SAFETY: two live pollfds.
            let got = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, millis) };
            if got == 0 {
                return false;
            }
            if fds[0].revents & libc::POLLIN != 0 {
                drain(self.inotify.as_raw_fd());
                self.armed_targets.clear();
            }
            if fds[1].revents & libc::POLLIN != 0 {
                drain(self.ring_read.as_raw_fd());
            }
            true
        }
    }
}

#[cfg(all(test, any(target_os = "macos", target_os = "linux")))]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("fs-wake-{name}-{}-{}", std::process::id(), uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn an_in_place_write_to_a_watched_file_ends_the_wait() {
        let dir = scratch("write");
        let file = dir.join("settings.json");
        std::fs::write(&file, "{}").unwrap();
        let mut waiter = Waiter::new();
        assert!(waiter.arm([file.as_path()]));
        assert!(!waiter.wait(Duration::from_millis(30)));
        let writer = {
            let file = file.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(50));
                use std::io::Write;
                let mut open = std::fs::OpenOptions::new().append(true).open(&file).unwrap();
                open.write_all(b" ").unwrap();
            })
        };
        assert!(waiter.wait(Duration::from_secs(10)));
        writer.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_file_created_under_a_missing_folder_ends_the_wait() {
        let dir = scratch("create");
        let file = dir.join("themes").join("dark.json");
        let mut waiter = Waiter::new();
        assert!(waiter.arm([file.as_path()]));
        std::fs::create_dir(dir.join("themes")).unwrap();
        assert!(waiter.wait(Duration::from_secs(10)));
        assert!(waiter.arm([file.as_path()]));
        std::fs::write(&file, "{}").unwrap();
        assert!(waiter.wait(Duration::from_secs(10)));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_atomic_replace_ends_the_wait() {
        let dir = scratch("replace");
        let file = dir.join("settings.json");
        std::fs::write(&file, "{}").unwrap();
        let mut waiter = Waiter::new();
        assert!(waiter.arm([file.as_path()]));
        let temp = dir.join(".settings.json.tmp");
        std::fs::write(&temp, "{\"a\":1}").unwrap();
        waiter.wait(Duration::from_millis(50));
        assert!(waiter.arm([file.as_path()]));
        std::fs::rename(&temp, &file).unwrap();
        assert!(waiter.wait(Duration::from_secs(10)));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_notifier_from_another_thread_ends_the_wait() {
        let mut waiter = Waiter::new();
        let notifier = waiter.notifier();
        let ringer = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(30));
            notifier.notify();
        });
        let started = Instant::now();
        assert!(waiter.wait(Duration::from_secs(10)));
        assert!(started.elapsed() < Duration::from_secs(5));
        ringer.join().unwrap();
        assert!(!waiter.wait(Duration::from_millis(20)));
    }

    #[test]
    fn rearming_without_changes_still_sleeps_until_timeout() {
        let dir = scratch("rearm-sleep");
        let file = dir.join("settings.json");
        std::fs::write(&file, "{}").unwrap();
        let mut waiter = Waiter::new();
        assert!(waiter.arm([file.as_path()]));
        assert!(waiter.arm([file.as_path()]));
        let started = Instant::now();
        assert!(!waiter.wait(Duration::from_millis(60)));
        assert!(started.elapsed() >= Duration::from_millis(40));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
