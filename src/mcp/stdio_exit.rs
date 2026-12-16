use std::time::Duration;

use tokio::process::Child;

pub(super) struct ServerChild(pub(super) Child, #[cfg(windows)] pub(super) tokio::task::AbortHandle);

// Tokio's kill_on_drop signals an id even if another waiter collected
// the child. Check ownership on cancellation as well as normal exit.
#[cfg(unix)]
impl Drop for ServerChild {
    fn drop(&mut self) {
        let _ = signal(&mut self.0, libc::SIGKILL);
    }
}

#[cfg(unix)]
pub(crate) const BUDGET: Duration = Duration::from_millis(500);
#[cfg(unix)]
const TERM_AFTER: Duration = Duration::from_millis(100);
const HELD: Duration = Duration::from_millis(50);

async fn live_servers() -> Vec<(String, ServerChild)> {
    let shared: Vec<super::SharedClient> = super::clients().lock().await.values().cloned().collect();
    let mut live = Vec::new();
    for client in shared {
        // A client held past the session's end belongs to work that was
        // stopped; it is skipped rather than waited for.
        let Ok(mut guard) = tokio::time::timeout(HELD, client.lock()).await else { continue };
        let client = &mut *guard;
        if let super::Link::Stdio { child: slot, .. } = &mut client.link {
            // A child whose exit was already collected has no id and
            // nothing left to stop.
            if slot.as_ref().is_some_and(|child| child.0.id().is_some()) {
                if let Some(child) = slot.take() {
                    live.push((client.server.clone(), child));
                }
            }
        }
    }
    live
}

#[cfg(unix)]
pub(crate) async fn stop_all() {
    let live = live_servers().await;
    futures_util::future::join_all(live.into_iter().map(|(server, child)| stop(server, child, BUDGET))).await;
}

#[cfg(windows)]
pub(crate) async fn stop_all() {
    let live = live_servers().await;
    futures_util::future::join_all(live.into_iter().map(|(_, child)| stop(child))).await;
}

#[cfg(windows)]
pub(super) async fn stop(mut owned: ServerChild) {
    // The stdout reader also owns a reply sender, so merely dropping
    // the client's sender cannot deliver EOF to a server blocked on input.
    owned.1.abort();
    if tokio::time::timeout(Duration::from_millis(300), owned.0.wait()).await.is_ok() {
        return;
    }
    if let Some(pid) = owned.0.id() {
        crate::skills::debug_log_line(&format!("[MCP] stdio server process {pid} is still running 300ms after stdin closed; terminating its process tree"));
        let _ = tokio::task::spawn_blocking(move || crate::platform::kill_tree(pid, crate::platform::SIGKILL)).await;
        let _ = tokio::time::timeout(Duration::from_millis(600), owned.0.wait()).await;
    }
}

#[cfg(unix)]
fn running(child: &mut Child) -> bool {
    matches!(child.try_wait(), Ok(None))
}

#[cfg(unix)]
fn signal(child: &mut Child, signal: libc::c_int) -> std::io::Result<()> {
    if !running(child) {
        return Err(std::io::ErrorKind::NotFound.into());
    }
    let pid = child.id().and_then(|id| libc::pid_t::try_from(id).ok()).filter(|id| *id > 0)
        .ok_or(std::io::ErrorKind::NotFound)?;
    // SAFETY: the id is this session's own server process, whose exit has
    // not been collected, so the id is still its own.
    if unsafe { libc::kill(pid, signal) } == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

#[cfg(unix)]
async fn stop(server: String, mut owned: ServerChild, budget: Duration) {
    let child = &mut owned.0;
    let log = |text: &str| crate::skills::debug_log_line(&format!("MCP server \"{server}\": {text}"));
    log("Sending SIGINT to MCP server process");
    if let Err(error) = signal(child, libc::SIGINT) {
        log(&format!("Error sending SIGINT: {error}"));
        return;
    }
    let started = tokio::time::Instant::now();
    let deadline = tokio::time::sleep_until(started + budget + TERM_AFTER);
    tokio::pin!(deadline);
    let mut term_sent = false;
    loop {
        let next = if term_sent { started + budget } else { started + TERM_AFTER };
        tokio::select! {
            biased;
            _ = child.wait() => {
                log("MCP server process closed");
                return;
            }
            () = &mut deadline => {
                log("Cleanup timeout reached, stopping process monitoring");
                return;
            }
            () = tokio::time::sleep_until(next) => {}
        }
        if term_sent {
            log("SIGTERM failed, sending SIGKILL to MCP server process");
            if let Err(error) = signal(child, libc::SIGKILL) {
                log(&format!("Error sending SIGKILL: {error}"));
            }
            return;
        }
        log("SIGINT failed, sending SIGTERM to MCP server process");
        if let Err(error) = signal(child, libc::SIGTERM) {
            log(&format!("Error sending SIGTERM: {error}"));
            return;
        }
        term_sent = true;
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn running_pid(pid: u32) -> bool {
        // SAFETY: signal 0 only checks that the process exists.
        unsafe { libc::kill(pid as libc::pid_t, 0) == 0 }
    }

    fn server(script: &str) -> Child {
        crate::platform::command_async("/bin/sh")
            .args(["-c", script])
            .stdin(std::process::Stdio::null())
            .spawn()
            .expect("spawn the fixture server")
    }

    #[tokio::test]
    async fn an_externally_reaped_server_cannot_be_signalled() {
        let mut child = server("exit 0");
        let pid = child.id().unwrap() as libc::pid_t;
        let mut status = 0;
        assert_eq!(unsafe { libc::waitpid(pid, &mut status, 0) }, pid);
        assert_eq!(signal(&mut child, 0).unwrap_err().kind(), std::io::ErrorKind::NotFound);
    }

    #[tokio::test]
    async fn a_server_that_ignores_eof_and_sigint_is_killed_within_the_budget() {
        let child = server("trap '' INT TERM; exec sleep 30");
        let pid = child.id().expect("pid");
        tokio::time::sleep(Duration::from_millis(150)).await;
        let started = std::time::Instant::now();
        stop("stubborn".into(), ServerChild(child), BUDGET).await;
        let took = started.elapsed();
        assert!(took >= Duration::from_millis(500) && took < Duration::from_millis(900), "{took:?}");
        let mut status = 0;
        let _ = unsafe { libc::waitpid(pid as libc::pid_t, &mut status, 0) };
        assert!(!running_pid(pid));
    }

    #[tokio::test]
    async fn a_server_that_exits_on_sigint_stops_as_it_exits() {
        let child = server("exec sleep 30");
        let pid = child.id().expect("pid");
        let started = std::time::Instant::now();
        stop("polite".into(), ServerChild(child), BUDGET).await;
        let took = started.elapsed();
        assert!(took < Duration::from_millis(45), "{took:?}");
        assert!(!running_pid(pid));
    }

    #[tokio::test]
    async fn a_server_that_exits_on_sigterm_stops_as_it_exits() {
        let child = server("trap '' INT; exec sleep 30");
        let pid = child.id().expect("pid");
        tokio::time::sleep(Duration::from_millis(150)).await;
        let started = std::time::Instant::now();
        stop("terminable".into(), ServerChild(child), BUDGET).await;
        let took = started.elapsed();
        assert!(took >= TERM_AFTER && took < Duration::from_millis(145), "{took:?}");
        assert!(!running_pid(pid));
    }
}
