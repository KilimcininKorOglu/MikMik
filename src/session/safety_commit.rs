//! Overlapped durability for safety decisions.
//!
//! A decision's marker is durable before anything it guards can run, so a
//! crash anywhere after that leaves the call pending. Its flushes may overlap
//! the review that decides the call ([`sync_in_background`]); they are joined
//! before the authorization audit returns and before the guard is finished.
//! What may overlap the
//! guarded action is everything after: making the authorization audit
//! durable, removing the marker once the audit is, and flushing the removal.
//! Until the removal lands the decision reads as pending, never as committed
//! without its audit.

use std::fs::File;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::{mpsc, Condvar, LazyLock, Mutex};

use anyhow::{Context, Result};

type Job = Box<dyn FnOnce() + Send + 'static>;

/// Long-lived flush workers: a decision would otherwise start two threads per
/// call to overlap its flushes. `None` when no worker could start.
static POOL: LazyLock<Option<mpsc::Sender<Job>>> = LazyLock::new(|| {
    let (sender, receiver) = mpsc::channel::<Job>();
    let receiver = std::sync::Arc::new(Mutex::new(receiver));
    let started = (0..3)
        .filter(|_| {
            let receiver = receiver.clone();
            std::thread::Builder::new()
                .name("session-flush".into())
                .spawn(move || loop {
                    let job = receiver.lock().unwrap_or_else(|error| error.into_inner()).recv();
                    match job {
                        Ok(job) => job(),
                        Err(_) => return,
                    }
                })
                .is_ok()
        })
        .count();
    (started > 0).then_some(sender)
});

fn run(job: Job) {
    match POOL.as_ref() {
        Some(sender) => {
            if let Err(mpsc::SendError(job)) = sender.send(job) {
                job();
            }
        }
        None => job(),
    }
}

/// Flushes every file at once: the first on this thread, the rest on the
/// workers. Returns once all are durable, with the first error.
pub(super) fn sync_concurrently(files: &[&File]) -> std::io::Result<()> {
    let Some((first, rest)) = files.split_first() else { return Ok(()) };
    let flush = sync_in_background(rest);
    let inline = super::fsync(first);
    let rest = flush.wait();
    inline?;
    rest
}

/// Flushes handed to the workers and not yet waited for. Nothing they make
/// durable may be relied on before [`Flush::wait`] returns `Ok`.
pub(super) struct Flush {
    results: mpsc::Receiver<std::io::Result<()>>,
    pending: usize,
    failure: Option<std::io::Error>,
}

/// Starts flushing every file on the workers and returns without waiting.
pub(super) fn sync_in_background(files: &[&File]) -> Flush {
    let (done, results) = mpsc::channel();
    let mut pending = 0;
    let mut failure = None;
    for file in files {
        match file.try_clone() {
            Ok(file) => {
                let done = done.clone();
                pending += 1;
                run(Box::new(move || {
                    let _ = done.send(super::fsync(&file));
                }));
            }
            Err(error) => {
                failure.get_or_insert(error);
            }
        }
    }
    Flush { results, pending, failure }
}

impl Flush {
    /// Returns once every flush has landed, with the first error.
    pub(super) fn wait(self) -> std::io::Result<()> {
        let Flush { results, pending, mut failure } = self;
        for _ in 0..pending {
            match results.recv() {
                Ok(Ok(())) => {}
                Ok(Err(error)) => {
                    failure.get_or_insert(error);
                }
                Err(_) => {
                    failure.get_or_insert_with(|| std::io::Error::other("Session flush worker stopped"));
                }
            }
        }
        failure.map_or(Ok(()), Err)
    }
}

struct Commits {
    next: u64,
    running: Vec<(u64, PathBuf)>,
    failed: Vec<PathBuf>,
}

static COMMITS: Mutex<Commits> = Mutex::new(Commits { next: 0, running: Vec::new(), failed: Vec::new() });
static COMMITTED: Condvar = Condvar::new();

/// Commits a decision whose marker was checked and whose audit is already
/// durable: the marker comes off and the removal is flushed off the caller's
/// thread. A failure leaves the decision pending on disk and refuses the
/// transcript's next decision.
pub(super) fn commit_in_background(transcript: &Path, dir: File, name: std::ffi::CString, marker: (u64, u64)) {
    let id = {
        let mut commits = COMMITS.lock().unwrap_or_else(|error| error.into_inner());
        commits.next += 1;
        let id = commits.next;
        commits.running.push((id, transcript.to_path_buf()));
        id
    };
    let transcript = transcript.to_path_buf();
    run(Box::new(move || {
        let removed = remove_marker(&dir, &name, marker);
        let ended = |result: Result<()>| {
            let mut commits = COMMITS.lock().unwrap_or_else(|error| error.into_inner());
            commits.running.retain(|(running, _)| *running != id);
            if let Err(error) = result {
                crate::skills::debug_log_at("ERROR", &format!("Could not commit a safety decision for {}: {error:#}", transcript.display()));
                if !commits.failed.contains(&transcript) {
                    commits.failed.push(transcript.clone());
                }
            }
            drop(commits);
            COMMITTED.notify_all();
        };
        if let Err(error) = removed {
            ended(Err(error));
            return;
        }
        // The marker is gone: a session closing now leaves no pending
        // decision. Until this flush lands a crash can still bring the
        // marker back, which reads as pending.
        ended(Ok(()));
        if let Err(error) = super::fsync(&dir) {
            ended(Err(anyhow::Error::new(error).context("Could not persist completed safety decision")));
        }
    }));
}

fn remove_marker(dir: &File, name: &std::ffi::CStr, marker: (u64, u64)) -> Result<()> {
    use std::os::unix::fs::MetadataExt;
    let existing = super::open_safety_file(dir, name, libc::O_RDONLY)?.metadata()?;
    if (existing.dev(), existing.ino()) != marker {
        anyhow::bail!("Session safety marker changed before completion");
    }
    // SAFETY: `unlinkat` on a directory descriptor `dir` owns, with a
    // NUL-terminated name.
    if unsafe { libc::unlinkat(dir.as_raw_fd(), name.as_ptr(), 0) } != 0 {
        return Err(std::io::Error::last_os_error()).context("Could not remove completed safety marker");
    }
    Ok(())
}

/// Waits until the transcript's decisions committing in the background have
/// their markers off (or have failed).
pub(crate) fn await_commits(transcript: &Path) {
    let mut commits = COMMITS.lock().unwrap_or_else(|error| error.into_inner());
    while commits.running.iter().any(|(_, running)| running == transcript) {
        commits = COMMITTED.wait(commits).unwrap_or_else(|error| error.into_inner());
    }
}

/// After [`await_commits`]: whether one of the transcript's decisions could
/// not be committed.
pub(super) fn commit_failed(transcript: &Path) -> bool {
    COMMITS.lock().unwrap_or_else(|error| error.into_inner()).failed.iter().any(|failed| failed == transcript)
}
