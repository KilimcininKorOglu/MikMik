use serde_json::Value;
use std::collections::BTreeMap;
use std::io::Read;
use crate::platform::UnixStream;
#[cfg(unix)]
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

const MAX_CLAIM: usize = 8 << 20;

struct Claim {
    cwd: PathBuf,
    env: BTreeMap<String, String>,
    argv: Vec<String>,
}

pub fn run(args: &[String]) -> i32 {
    let [socket] = args else {
        eprintln!("[bg-spare] missing claim sock path");
        return 2;
    };
    let socket = PathBuf::from(socket);
    let token = claim_token();
    if token.len() < 32 {
        eprintln!("[bg-spare] claim recv failed: no claim token");
        return 1;
    }
    let listener = match crate::bg_host::bind(&socket) {
        Ok(listener) => listener,
        Err(error) => {
            eprintln!("[bg-spare] claim recv failed: {error}");
            return 1;
        }
    };
    watch_host(socket.clone());
    let uid = crate::platform::getuid().unwrap_or(0);
    let claim = listener.incoming().flatten().find_map(|stream| {
        if !crate::bg_host::peer_is(&stream, uid) {
            return None;
        }
        receive(stream, Some(&token))
    });
    drop(listener);
    let Some(claim) = claim else {
        let _ = std::fs::remove_file(&socket);
        return 1;
    };
    // The service reads a claim socket still there, once the spare's end
    // is confirmed, as proof it never became the session: it goes first.
    if let Err(error) = std::fs::remove_file(&socket) {
        if error.kind() != std::io::ErrorKind::NotFound {
            eprintln!("[bg-spare] post-claim init failed: removing {}: {error}", socket.display());
            return 1;
        }
    }
    become_session(claim)
}

const PRELOAD_SOCKET: &str = "/home/claude/.claude/remote/spare.sock";

pub fn run_preload(args: &[String]) -> i32 {
    let socket = PathBuf::from(args.first().map_or(PRELOAD_SOCKET, String::as_str));
    let pid_file = PathBuf::from(format!("{}.pid", socket.display()));
    if let Some(dir) = socket.parent() {
        let _ = std::fs::create_dir_all(dir);
        let _ = crate::platform::set_mode(dir, 0o700);
    }
    let _ = std::fs::remove_file(&socket);
    let listener = match crate::platform::UnixListener::bind(&socket) {
        Ok(listener) => listener,
        Err(_) => {
            eprintln!("[preload] claim recv failed: Failed to listen at {}", socket.display());
            return 1;
        }
    };
    let _ = std::fs::write(&pid_file, std::process::id().to_string());
    let _ = crate::platform::set_mode(&pid_file, 0o600);
    let cleanup = |socket: &Path, pid_file: &Path| {
        let _ = std::fs::remove_file(socket);
        let _ = std::fs::remove_file(pid_file);
    };
    {
        let (socket, pid_file) = (socket.clone(), pid_file.clone());
        let mut signals = match signal_hook_wait() {
            Some(signals) => signals,
            None => return 1,
        };
        std::thread::spawn(move || {
            signals.wait();
            let _ = std::fs::remove_file(&socket);
            let _ = std::fs::remove_file(&pid_file);
            std::process::exit(0);
        });
    }
    let claim = listener.incoming().flatten().find_map(|stream| receive(stream, None));
    drop(listener);
    cleanup(&socket, &pid_file);
    match claim {
        Some(claim) => become_session(claim),
        None => 1,
    }
}

#[cfg(unix)]
struct SignalWait(std::os::fd::OwnedFd);

#[cfg(unix)]
impl SignalWait {
    fn wait(&mut self) {
        use std::io::Read;
        let mut byte = [0u8; 1];
        let mut file = std::fs::File::from(self.0.try_clone().expect("signal pipe"));
        let _ = file.read(&mut byte);
    }
}

#[cfg(unix)]
static SIGNAL_PIPE: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(-1);

#[cfg(unix)]
extern "C" fn on_signal(_: libc::c_int) {
    let fd = SIGNAL_PIPE.load(std::sync::atomic::Ordering::Relaxed);
    if fd >= 0 {
        // SAFETY: write(2) is async-signal-safe and `fd` is the pipe's write end.
        unsafe { libc::write(fd, [1u8].as_ptr().cast(), 1) };
    }
}

#[cfg(unix)]
fn signal_hook_wait() -> Option<SignalWait> {
    use std::os::fd::FromRawFd;
    let mut fds = [0 as libc::c_int; 2];
    // SAFETY: `fds` holds the two descriptors pipe(2) fills in.
    if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
        return None;
    }
    SIGNAL_PIPE.store(fds[1], std::sync::atomic::Ordering::Relaxed);
    for signal in [libc::SIGTERM, libc::SIGHUP, libc::SIGINT] {
        // SAFETY: the handler only calls the async-signal-safe write(2).
        unsafe { libc::signal(signal, on_signal as *const () as libc::sighandler_t) };
    }
    // SAFETY: fds[0] is a descriptor this function just created and owns.
    Some(SignalWait(unsafe { std::os::fd::OwnedFd::from_raw_fd(fds[0]) }))
}

#[cfg(windows)]
struct SignalWait(std::sync::mpsc::Receiver<()>);

#[cfg(windows)]
impl SignalWait {
    fn wait(&mut self) {
        let _ = self.0.recv();
    }
}

#[cfg(windows)]
static SIGNAL_SENDER: std::sync::OnceLock<std::sync::mpsc::Sender<()>> = std::sync::OnceLock::new();

#[cfg(windows)]
unsafe extern "system" fn on_console_event(event: u32) -> windows_sys::core::BOOL {
    use windows_sys::Win32::System::Console::{CTRL_CLOSE_EVENT, CTRL_C_EVENT, CTRL_LOGOFF_EVENT, CTRL_SHUTDOWN_EVENT};
    if !matches!(event, CTRL_C_EVENT | CTRL_CLOSE_EVENT | CTRL_LOGOFF_EVENT | CTRL_SHUTDOWN_EVENT) {
        return 0;
    }
    if let Some(sender) = SIGNAL_SENDER.get() {
        let _ = sender.send(());
    }
    // The waiting thread cleans up and exits; returning from a close event
    // would end the process before it can.
    std::thread::sleep(Duration::from_secs(5));
    1
}

#[cfg(windows)]
fn signal_hook_wait() -> Option<SignalWait> {
    let (sender, receiver) = std::sync::mpsc::channel();
    SIGNAL_SENDER.set(sender).ok()?;
    // SAFETY: a handler with the signature the console expects, for the
    // life of the process.
    if unsafe { windows_sys::Win32::System::Console::SetConsoleCtrlHandler(Some(on_console_event), 1) } == 0 {
        return None;
    }
    Some(SignalWait(receiver))
}

fn claim_token() -> String {
    let mut token = crate::runtime_env::var("CLAUDE_BG_CLAIM_AUTH").unwrap_or_default();
    crate::runtime_env::remove_var("CLAUDE_BG_CLAIM_AUTH");
    if let Ok(path) = crate::runtime_env::var("CLAUDE_BG_SOCKET_TOKENS_PATH") {
        crate::runtime_env::remove_var("CLAUDE_BG_SOCKET_TOKENS_PATH");
        let stored = std::fs::read_to_string(&path)
            .ok()
            .and_then(|text| serde_json::from_str::<Value>(&text).ok())
            .and_then(|value| value.get("claimAuth").and_then(Value::as_str).map(str::to_string));
        let _ = std::fs::remove_file(&path);
        match stored {
            Some(stored) => token = stored,
            None => eprintln!("[bg-spare] tokens file unreadable; claim gate degraded"),
        }
    }
    token
}

fn watch_host(socket: PathBuf) {
    let parent = crate::platform::parent_pid();
    std::thread::spawn(move || loop {
        std::thread::sleep(Duration::from_secs(2));
        if crate::platform::parent_pid() != parent {
            let _ = std::fs::remove_file(&socket);
            std::process::exit(0);
        }
    });
}

fn receive(mut stream: UnixStream, token: Option<&str>) -> Option<Claim> {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
    let mut line = Vec::new();
    let mut chunk = [0u8; 65536];
    loop {
        let read = stream.read(&mut chunk).ok().filter(|read| *read > 0)?;
        line.extend_from_slice(&chunk[..read]);
        if let Some(end) = line.iter().position(|byte| *byte == b'\n') {
            line.truncate(end);
            break;
        }
        if line.len() > MAX_CLAIM {
            return None;
        }
    }
    let frame = serde_json::from_slice::<Value>(&line).ok()?;
    if let Some(token) = token {
        let presented = frame.get("auth").and_then(Value::as_str)?;
        if !crate::bg_host::same_token(presented, token) {
            return None;
        }
    }
    let cwd = PathBuf::from(frame.get("cwd")?.as_str()?);
    let env = frame
        .get("env")?
        .as_object()?
        .iter()
        .filter_map(|(name, value)| Some((name.clone(), value.as_str()?.to_string())))
        .collect();
    let argv = frame
        .get("argv")?
        .as_array()?
        .iter()
        .map(|arg| arg.as_str().map(str::to_string))
        .collect::<Option<Vec<_>>>()?;
    Some(Claim { cwd, env, argv })
}

fn become_session(claim: Claim) -> i32 {
    let job_dir = claim.env.get("CLAUDE_JOB_DIR").filter(|dir| !dir.is_empty()).map(PathBuf::from);
    let failed = |code: &str, message: String| {
        crate::daemon::sidecar::set_cause(&format!("spare_postclaim:{code}"), job_dir.as_deref());
        eprintln!("[bg-spare] post-claim init failed: {message}");
        1
    };
    if !claim.cwd.is_absolute() {
        return failed("Error", format!("{} is not a usable folder", claim.cwd.display()));
    }
    if let Err(error) = std::env::set_current_dir(&claim.cwd) {
        let from = std::env::current_dir().map(|dir| dir.display().to_string()).unwrap_or_default();
        let (code, words) = errno_words(&error);
        return failed(code, format!("{code}: {words}, chdir '{from}' -> '{}'", claim.cwd.display()));
    }
    let current: BTreeMap<String, String> = crate::runtime_env::vars().collect();
    let mut env = crate::bg_env::claim_env(&current, &claim.env);
    // The session keeps this process's command line, as 2.1.346 does
    // (337@344167285), and takes the claimed arguments from here.
    env.insert(crate::argv::CLAIMED_ARGV.into(), serde_json::json!(claim.argv).to_string());
    let exe = match std::env::current_exe() {
        Ok(exe) => exe,
        Err(error) => {
            eprintln!("[bg-spare] post-claim init failed: locating this binary: {error}");
            return 1;
        }
    };
    let error = exec(&exe, &env);
    eprintln!("[bg-spare] post-claim init failed: {error}");
    1
}

fn errno_words(error: &std::io::Error) -> (&'static str, String) {
    match error.raw_os_error().filter(|_| cfg!(unix)) {
        Some(1) => ("EPERM", "operation not permitted".into()),
        Some(2) => ("ENOENT", "no such file or directory".into()),
        Some(13) => ("EACCES", "permission denied".into()),
        Some(20) => ("ENOTDIR", "not a directory".into()),
        _ => ("Error", error.to_string()),
    }
}

#[cfg(unix)]
fn exec(exe: &Path, env: &BTreeMap<String, String>) -> std::io::Error {
    let mut own = std::env::args_os();
    let program = own.next().unwrap_or_else(|| "claude".into());
    std::process::Command::new(exe).arg0(program).args(own).env_clear().envs(env).exec()
}

#[cfg(windows)]
fn exec(exe: &Path, env: &BTreeMap<String, String>) -> std::io::Error {
    match std::process::Command::new(exe).args(std::env::args_os().skip(1)).env_clear().envs(env).status() {
        Ok(status) => std::process::exit(status.code().unwrap_or(1)),
        Err(error) => error,
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn a_spare_that_cannot_enter_the_claimed_folder_says_why_in_the_job() {
        let job = std::env::temp_dir().join(format!("bg-spare-claim-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&job).unwrap();
        let claim = |cwd: &str| Claim {
            cwd: PathBuf::from(cwd),
            env: BTreeMap::from([("CLAUDE_JOB_DIR".to_string(), job.display().to_string())]),
            argv: vec!["--version".into()],
        };
        let gone = job.join("gone");
        assert_eq!(become_session(claim(&gone.display().to_string())), 1);
        assert_eq!(crate::daemon::sidecar::take_cause(&job).as_deref(), Some("spare_postclaim:ENOENT"));
        assert_eq!(become_session(claim("relative/folder")), 1);
        assert_eq!(crate::daemon::sidecar::take_cause(&job).as_deref(), Some("spare_postclaim:Error"));
        std::fs::remove_dir_all(&job).unwrap();
    }

    // A claimed spare keeps the command line `ps` shows for it, as 2.1.346
    // does (337@344167285), and runs the claimed arguments.
    #[test]
    fn a_claimed_spare_keeps_its_command_line_and_runs_the_claimed_arguments() {
        use std::io::Write;
        const NAME: &str = "bg_spare::tests::a_claimed_spare_keeps_its_command_line_and_runs_the_claimed_arguments";
        const PHASE: &str = "CLAUDE_TEST_BG_SPARE_PHASE";
        const SOCKET: &str = "CLAUDE_TEST_BG_SPARE_SOCKET";
        let own = [NAME, "--exact", "--nocapture", "--test-threads=1"];
        match crate::runtime_env::var(PHASE).as_deref() {
            Ok("spare") => std::process::exit(run(&[crate::runtime_env::var(SOCKET).unwrap()])),
            Ok("claimed") => {
                crate::argv::take_claimed();
                let kept: Vec<String> = std::env::args_os().map(|arg| arg.into_string().unwrap()).collect();
                assert_eq!(kept[0], "claude bg-spare");
                assert_eq!(kept[1..], own);
                assert_eq!(crate::argv::args().collect::<Vec<_>>(), ["claude bg-spare", "--session-id", "s1", "two words"]);
                assert!(crate::runtime_env::var_os(crate::argv::CLAIMED_ARGV).is_none());
                assert!(crate::runtime_env::var_os("CLAUDE_BG_CLAIM_AUTH").is_none());
                println!("claimed in {}", std::env::current_dir().unwrap().display());
                return;
            }
            _ => {}
        }
        let dir = PathBuf::from(format!("/tmp/bgsp-{}", &uuid::Uuid::new_v4().simple().to_string()[..8]));
        std::fs::create_dir_all(&dir).unwrap();
        let dir = dir.canonicalize().unwrap();
        let socket = dir.join("c.sock");
        let token = "0123456789abcdef0123456789abcdef";
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .arg0("claude bg-spare")
            .args(own)
            .env(PHASE, "spare")
            .env(SOCKET, &socket)
            .env("CLAUDE_BG_CLAIM_AUTH", token)
            .env_remove("CLAUDE_BG_SOCKET_TOKENS_PATH")
            .env_remove(crate::argv::CLAIMED_ARGV)
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let started = std::time::Instant::now();
        let mut stream = loop {
            match UnixStream::connect(&socket) {
                Ok(stream) => break stream,
                Err(_) if started.elapsed() < Duration::from_secs(20) => std::thread::sleep(Duration::from_millis(20)),
                Err(error) => {
                    let _ = child.kill();
                    panic!("the spare never listened: {error}");
                }
            }
        };
        let frame = serde_json::json!({
            "cwd": dir,
            "env": {PHASE: "claimed"},
            "argv": ["--session-id", "s1", "two words"],
            "sessionId": "s1",
            "auth": token,
        });
        stream.write_all(format!("{frame}\n").as_bytes()).unwrap();
        drop(stream);
        while child.try_wait().unwrap().is_none() {
            if started.elapsed() > Duration::from_secs(60) {
                let _ = child.kill();
                panic!("the claimed spare never finished");
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let output = child.wait_with_output().unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(output.status.success(), "{stdout}");
        assert!(stdout.contains(&format!("claimed in {}", dir.display())), "{stdout}");
        assert!(stdout.contains("1 passed"), "{stdout}");
        assert!(!socket.exists());
    }
}