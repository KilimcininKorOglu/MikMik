use serde_json::{json, Value};
use std::collections::VecDeque;
use std::fs::File;
use std::io::{Read, Write};
#[cfg(unix)]
use std::os::fd::{AsRawFd, FromRawFd};
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use crate::platform::{ExitStatusExt, OpenOptionsExt, UnixListener, UnixStream};
#[cfg(unix)]
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

pub(crate) const DATA: u8 = 0;
pub(crate) const CONTROL: u8 = 1;
pub(crate) const MAX_PAYLOAD: usize = 1 << 20;
const RING_BYTES: usize = 256 * 1024;
const EXIT_GRACE: Duration = Duration::from_secs(5);
#[cfg(unix)]
const ORPHAN_LIMIT: Duration = Duration::from_secs(60);
#[cfg(unix)]
const WATCHDOG_TICK: Duration = Duration::from_secs(5);
#[cfg(windows)]
const CLOSE_GRACE: Duration = Duration::from_secs(5);
const BREADCRUMB_MAX: u64 = 1 << 20;
const AUTH_WAIT: Duration = Duration::from_secs(10);
pub(crate) const GATE_LIMIT: Duration = Duration::from_secs(60);
const KILL_WAIT: Duration = Duration::from_secs(4);
#[cfg(unix)]
const TERM_GRACE: Duration = Duration::from_secs(5);
const END_WAIT: Duration = Duration::from_secs(2);

pub(crate) fn write_frame(stream: &mut impl Write, kind: u8, payload: &[u8]) -> std::io::Result<()> {
    let mut frame = Vec::with_capacity(payload.len() + 5);
    frame.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    frame.push(kind);
    frame.extend_from_slice(payload);
    stream.write_all(&frame)
}

pub(crate) fn write_control(stream: &mut impl Write, message: &Value) -> std::io::Result<()> {
    write_frame(stream, CONTROL, message.to_string().as_bytes())
}

fn write_data(stream: &mut impl Write, bytes: &[u8]) -> std::io::Result<()> {
    bytes.chunks(MAX_PAYLOAD).try_for_each(|chunk| write_frame(stream, DATA, chunk))
}

pub(crate) fn read_frame(stream: &mut impl Read) -> std::io::Result<(u8, Vec<u8>)> {
    let mut header = [0u8; 5];
    stream.read_exact(&mut header)?;
    let length = u32::from_be_bytes([header[0], header[1], header[2], header[3]]) as usize;
    if length > MAX_PAYLOAD {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, format!("frame too large ({length} > {MAX_PAYLOAD})")));
    }
    if header[4] != DATA && header[4] != CONTROL {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, format!("unknown frame kind {}", header[4])));
    }
    let mut body = vec![0u8; length];
    stream.read_exact(&mut body)?;
    Ok((header[4], body))
}

pub(crate) fn control_type(message: &Value) -> &str {
    message.get("t").and_then(Value::as_str).unwrap_or_default()
}

fn beside(socket: &Path, suffix: &str) -> PathBuf {
    #[cfg(windows)]
    {
        let text = socket.to_string_lossy();
        let name = text.rsplit('\\').next().unwrap_or_default();
        crate::config::config_dir().join("daemon").join("pty-pids").join(format!("{name}.{suffix}"))
    }
    #[cfg(not(windows))]
    {
        let mut path = socket.as_os_str().to_owned();
        path.push(".");
        path.push(suffix);
        PathBuf::from(path)
    }
}

pub(crate) fn breadcrumb_path(socket: &Path) -> PathBuf {
    beside(socket, "err")
}

pub(crate) const SIDE_FILES: [&str; 3] = ["err", "late", "err.read"];

pub(crate) fn open_breadcrumb(socket: &Path) -> Option<File> {
    let path = breadcrumb_path(socket);
    #[cfg(windows)]
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .custom_flags(crate::platform::O_NOFOLLOW)
        .open(path)
        .ok()
}

pub(crate) struct Greeting {
    pub(crate) replay: Vec<u8>,
    pub(crate) stderr: String,
    pub(crate) repl_pid: Option<u32>,
}

pub(crate) fn connect(socket: &Path, auth: &str) -> Result<(UnixStream, Greeting), String> {
    let uid = crate::platform::getuid().unwrap_or(0);
    let stream = crate::daemon_client::connect_trusted(socket, uid)?;
    handshake(stream, socket, auth)
}

pub(crate) fn handshake(mut stream: UnixStream, socket: &Path, auth: &str) -> Result<(UnixStream, Greeting), String> {
    let stderr = take_breadcrumb(socket);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
    write_control(&mut stream, &json!({"t": "pong"})).map_err(|error| error.to_string())?;
    if !auth.is_empty() {
        write_control(&mut stream, &json!({"t": "auth", "token": auth})).map_err(|error| error.to_string())?;
    }
    let mut greeted = false;
    let mut replay = Vec::new();
    let mut repl_pid = None;
    loop {
        let (kind, payload) = read_frame(&mut stream).map_err(|error| format!("host greeting: {error}"))?;
        if kind == DATA {
            if greeted {
                replay.extend_from_slice(&payload);
            }
            continue;
        }
        let message = serde_json::from_slice::<Value>(&payload).map_err(|_| "host greeting: bad ctrl json")?;
        match control_type(&message) {
            "hello" => {
                greeted = true;
                repl_pid = message.get("replPid").and_then(Value::as_u64).and_then(|pid| u32::try_from(pid).ok()).filter(|pid| *pid > 1);
            }
            "live" if greeted => break,
            "ping" => {
                let _ = write_control(&mut stream, &json!({"t": "pong"}));
            }
            _ => {}
        }
    }
    let _ = stream.set_read_timeout(None);
    Ok((stream, Greeting { replay, stderr, repl_pid }))
}

pub(crate) fn take_breadcrumb(socket: &Path) -> String {
    let path = breadcrumb_path(socket);
    let read = beside(socket, "err.read");
    if std::fs::rename(&path, &read).is_err() {
        return String::new();
    }
    let mut text = Vec::new();
    if let Ok(file) = std::fs::OpenOptions::new().read(true).custom_flags(crate::platform::O_NOFOLLOW).open(&read) {
        let _ = file.take(BREADCRUMB_MAX).read_to_end(&mut text);
    }
    let _ = std::fs::remove_file(&read);
    String::from_utf8_lossy(&text).trim().chars().take(2000).collect()
}

pub(crate) fn kill_host(socket: &Path, auth: &str) -> bool {
    kill_host_report(socket, auth).is_some()
}

pub(crate) fn kill_host_report(socket: &Path, auth: &str) -> Option<Value> {
    ask_kill(socket, auth, KILL_WAIT + Duration::from_secs(1), &["exit"])
}

pub(crate) fn end_host(socket: &Path, auth: &str) -> bool {
    ask_kill(socket, auth, END_WAIT, &["signalled", "exit"]).is_some()
}

fn ask_kill(socket: &Path, auth: &str, wait: Duration, until: &[&str]) -> Option<Value> {
    let uid = crate::platform::getuid().unwrap_or(0);
    let mut stream = crate::daemon_client::connect_trusted(socket, uid).ok()?;
    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
    write_control(&mut stream, &json!({"t": "pong"}))
        .and_then(|()| write_control(&mut stream, &json!({"t": "kill", "sig": "SIGTERM", "token": auth})))
        .ok()?;
    let deadline = Instant::now() + wait;
    while let Some(left) = deadline.checked_duration_since(Instant::now()).filter(|left| !left.is_zero()) {
        let _ = stream.set_read_timeout(Some(left));
        let (kind, payload) = read_frame(&mut stream).ok()?;
        if kind == CONTROL {
            if let Some(message) = serde_json::from_slice::<Value>(&payload).ok().filter(|message| until.contains(&control_type(message))) {
                return Some(message);
            }
        }
    }
    None
}

pub(crate) fn reap_host(socket: &Path) -> bool {
    let uid = crate::platform::getuid().unwrap_or(0);
    let Ok(mut stream) = crate::daemon_client::connect_trusted(socket, uid) else { return false };
    std::thread::spawn(move || {
        let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
        if write_control(&mut stream, &json!({"t": "kill", "sig": "SIGTERM"})).is_ok() {
            let mut sink = [0u8; 65536];
            while matches!(stream.read(&mut sink), Ok(read) if read > 0) {}
        }
    });
    true
}

struct State {
    ring: VecDeque<Vec<u8>>,
    ring_bytes: usize,
    controller: Option<(u64, UnixStream)>,
    connections: u64,
    alone_since: Instant,
    exited: Option<Value>,
    delivered: bool,
    #[cfg(unix)]
    ended: bool,
}

struct Host {
    token: String,
    uid: u32,
    socket: PathBuf,
    master: File,
    child_pid: u32,
    #[cfg(unix)]
    term_grace: Duration,
    #[cfg(windows)]
    console: Arc<crate::platform::pty::Pty>,
    #[cfg(windows)]
    closed: std::sync::atomic::AtomicBool,
    #[cfg(windows)]
    fresh: std::sync::atomic::AtomicBool,
    state: Mutex<State>,
    heard: Condvar,
}

pub fn run(args: &[String]) -> i32 {
    match serve(args) {
        Ok(code) => code,
        Err(error) => {
            eprintln!("bg-pty-host: {error}");
            1
        }
    }
}

fn serve(args: &[String]) -> Result<i32, String> {
    let (socket, cols, rows, program) = match args {
        [socket, cols, rows, dash, program @ ..] if dash == "--" && !program.is_empty() => (
            PathBuf::from(socket),
            cols.parse::<u16>().map_err(|_| "bad cols")?,
            rows.parse::<u16>().map_err(|_| "bad rows")?,
            program,
        ),
        _ => return Err("bad argv: --bg-pty-host <sock> <cols> <rows> -- <file> [args...]".into()),
    };
    let token = std::env::var("CLAUDE_BG_PTY_AUTH").map_err(|_| "CLAUDE_BG_PTY_AUTH is not set")?;
    if token.len() < 32 {
        return Err("CLAUDE_BG_PTY_AUTH is too short".into());
    }
    // SAFETY: the variables are removed before any thread or child exists.
    unsafe { std::env::remove_var("CLAUDE_BG_PTY_AUTH") };
    let gated = std::env::var("CLAUDE_BG_PTY_GATED").is_ok_and(|value| value == "1");
    // SAFETY: as above.
    unsafe { std::env::remove_var("CLAUDE_BG_PTY_GATED") };
    let uid = crate::platform::getuid().unwrap_or(0);
    // SAFETY: getppid has no preconditions and cannot fail.
    #[cfg(unix)]
    let parent = unsafe { libc::getppid() };
    let listener = bind(&socket)?;
    let first = if gated {
        match await_controller(&listener, &token, uid) {
            Some(stream) => Some(stream),
            None => {
                remove_socket(&socket);
                return Ok(1);
            }
        }
    } else {
        None
    };
    #[cfg(unix)]
    let (master, mut child) = spawn(&program[0], &program[1..], cols, rows)?;
    #[cfg(unix)]
    let child_pid = child.id();
    #[cfg(windows)]
    let (console, terminal_output, master) = crate::platform::pty::spawn(&program[0], &program[1..], cols, rows)
        .map_err(|error| format!("spawn failed: {error}"))?;
    #[cfg(windows)]
    let child_pid = console.id();
    let host = Arc::new(Host {
        token,
        uid,
        socket: socket.clone(),
        master,
        child_pid,
        #[cfg(unix)]
        term_grace: TERM_GRACE,
        #[cfg(windows)]
        console: Arc::new(console),
        #[cfg(windows)]
        closed: std::sync::atomic::AtomicBool::new(false),
        #[cfg(windows)]
        fresh: std::sync::atomic::AtomicBool::new(false),
        state: Mutex::new(State {
            ring: VecDeque::new(),
            ring_bytes: 0,
            controller: None,
            connections: 0,
            alone_since: Instant::now(),
            exited: None,
            delivered: false,
            #[cfg(unix)]
            ended: false,
        }),
        heard: Condvar::new(),
    });
    let reader = host.clone();
    let (drained, output) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        #[cfg(unix)]
        let terminal_output = reader.master.try_clone();
        #[cfg(windows)]
        let terminal_output = Ok::<File, std::io::Error>(terminal_output);
        if let Ok(terminal_output) = terminal_output {
            reader.pump(terminal_output);
        }
        let _ = drained.send(());
    });
    let accepter = host.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let host = accepter.clone();
            std::thread::spawn(move || host.serve_controller(stream));
        }
    });
    if let Some(stream) = first {
        let controller = host.clone();
        std::thread::spawn(move || controller.attach_controller(stream));
    }
    #[cfg(unix)]
    {
        let watchdog = host.clone();
        std::thread::spawn(move || watchdog.watch_parent(parent));
    }
    #[cfg(unix)]
    let status = host.wait_session(&mut child).map_err(|error| format!("waiting for the session: {error}"))?;
    #[cfg(windows)]
    let status = host.console.wait().map_err(|error| format!("waiting for the session: {error}"))?;
    // A pseudo-console keeps its output pipe open until it is closed: once
    // the output has gone quiet (two quiet 5 ms ticks, at most twenty), it
    // is closed, unless a `kill` already did (`if(!C) y.close()`).
    #[cfg(windows)]
    {
        use std::sync::atomic::Ordering;
        let mut quiet = 0;
        for _ in 0..20 {
            host.fresh.store(false, Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(5));
            if host.fresh.load(Ordering::SeqCst) {
                quiet = 0;
            } else {
                quiet += 1;
                if quiet >= 2 {
                    break;
                }
            }
        }
        host.console.close();
    }
    // The terminal can still hold the session's last output; a descendant
    // can keep it open past the session's end, so the wait is bounded.
    let _ = output.recv_timeout(Duration::from_millis(500));
    let code = status.code().unwrap_or_else(|| 128 + status.signal().unwrap_or(0));
    let mut exit = json!({"t": "exit", "code": code});
    #[cfg(unix)]
    if let Some(name) = status.signal().and_then(signal_name) {
        exit["signal"] = json!(name);
    }
    if let Ok(mut state) = host.state.lock() {
        state.exited = Some(exit.clone());
        if let Some((_, controller)) = state.controller.as_mut() {
            state.delivered = write_control(controller, &exit).is_ok();
        }
        // Nobody heard it: give a controller a moment to connect.
        let deadline = Instant::now() + EXIT_GRACE;
        while !state.delivered {
            let Some(left) = deadline.checked_duration_since(Instant::now()).filter(|left| !left.is_zero()) else { break };
            state = match host.heard.wait_timeout(state, left) {
                Ok((state, _)) => state,
                Err(_) => return Ok(code),
            };
        }
        if let Some((_, controller)) = state.controller.take() {
            let _ = controller.shutdown(std::net::Shutdown::Both);
        }
    }
    remove_socket(&socket);
    Ok(code)
}

fn remove_socket(socket: &Path) {
    #[cfg(unix)]
    let _ = std::fs::remove_file(socket);
    #[cfg(windows)]
    let _ = socket;
}

#[cfg(unix)]
pub(crate) fn signal_name(signal: i32) -> Option<&'static str> {
    Some(match signal {
        libc::SIGHUP => "SIGHUP",
        libc::SIGINT => "SIGINT",
        libc::SIGQUIT => "SIGQUIT",
        libc::SIGABRT => "SIGABRT",
        libc::SIGKILL => "SIGKILL",
        libc::SIGSEGV => "SIGSEGV",
        libc::SIGPIPE => "SIGPIPE",
        libc::SIGTERM => "SIGTERM",
        libc::SIGBUS => "SIGBUS",
        _ => return None,
    })
}

#[cfg(unix)]
pub(crate) fn bind(socket: &Path) -> Result<UnixListener, String> {
    if let Ok(meta) = std::fs::symlink_metadata(socket) {
        use std::os::unix::fs::FileTypeExt;
        if !meta.file_type().is_socket() {
            return Err(format!("refusing to replace {}: not a socket", socket.display()));
        }
        let _ = std::fs::remove_file(socket);
    }
    let listener = UnixListener::bind(socket).map_err(|error| format!("binding {}: {error}", socket.display()))?;
    std::fs::set_permissions(socket, std::fs::Permissions::from_mode(0o600))
        .map_err(|error| format!("chmod {}: {error}", socket.display()))?;
    Ok(listener)
}

#[cfg(windows)]
pub(crate) fn bind(socket: &Path) -> Result<UnixListener, String> {
    UnixListener::bind(socket).map_err(|error| format!("binding {}: {error}", socket.display()))
}

fn await_controller(listener: &UnixListener, token: &str, uid: u32) -> Option<UnixStream> {
    let started = Instant::now();
    listener.set_nonblocking(true).ok()?;
    loop {
        if started.elapsed() >= GATE_LIMIT {
            return None;
        }
        let mut stream = match listener.accept() {
            Ok((stream, _)) => stream,
            Err(_) => {
                std::thread::sleep(Duration::from_millis(50));
                continue;
            }
        };
        if stream.set_nonblocking(false).is_err() || !peer_is(&stream, uid) {
            continue;
        }
        let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
        let left = GATE_LIMIT.saturating_sub(started.elapsed()).max(Duration::from_millis(100));
        let _ = stream.set_read_timeout(Some(AUTH_WAIT.min(left)));
        let mut warned = false;
        let authenticated = loop {
            let Ok((kind, payload)) = read_frame(&mut stream) else { break false };
            if kind == DATA {
                if !warned {
                    warned = true;
                    let _ = write_control(&mut stream, &json!({"t": "auth-required"}));
                }
                continue;
            }
            let Ok(message) = serde_json::from_slice::<Value>(&payload) else { break false };
            let presented = message.get("token").and_then(Value::as_str).unwrap_or_default();
            match control_type(&message) {
                "auth" if same_token(presented, token) => break true,
                // Ended before it ever started the session, by a reaper (no
                // token) or the token's holder: the sender is told so, and
                // the host exits with no session to run. Someone else's
                // token is ignored.
                "kill" if message.get("token").is_none() || same_token(presented, token) => {
                    let _ = write_control(&mut stream, &json!({"t": "exit", "code": 0, "started": false}));
                    return None;
                }
                _ => {}
            }
        };
        if authenticated {
            listener.set_nonblocking(false).ok()?;
            return Some(stream);
        }
    }
}

#[cfg(unix)]
fn spawn(program: &str, args: &[String], cols: u16, rows: u16) -> Result<(File, std::process::Child), String> {
    let mut master_fd: libc::c_int = -1;
    let mut slave_fd: libc::c_int = -1;
    let mut size = libc::winsize { ws_row: rows, ws_col: cols, ws_xpixel: 0, ws_ypixel: 0 };
    // SAFETY: the out-pointers are valid; a null name and termios are allowed.
    let opened = unsafe {
        libc::openpty(&mut master_fd, &mut slave_fd, std::ptr::null_mut(), std::ptr::null_mut(), &mut size)
    };
    if opened != 0 {
        return Err(format!("openpty: {}", std::io::Error::last_os_error()));
    }
    // SAFETY: openpty returned two fresh descriptors that nothing else owns.
    let (master, slave) = unsafe { (File::from_raw_fd(master_fd), File::from_raw_fd(slave_fd)) };
    for fd in [master_fd, slave_fd] {
        // SAFETY: fd is open; FD_CLOEXEC keeps it out of the child's exec.
        unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) };
    }
    let stdio = |file: &File| file.try_clone().map(std::process::Stdio::from).map_err(|error| error.to_string());
    let mut command = crate::platform::command(program);
    command.args(args).stdin(stdio(&slave)?).stdout(stdio(&slave)?).stderr(stdio(&slave)?);
    if args.first().is_some_and(|arg| arg == "--bg-spare") {
        command.arg0("claude bg-spare");
    }
    // SAFETY: only async-signal-safe calls run between fork and exec.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() < 0 {
                return Err(std::io::Error::last_os_error());
            }
            if libc::ioctl(0, libc::TIOCSCTTY as _, 0) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let child = command.spawn().map_err(|error| format!("starting the session: {error}"))?;
    drop(slave);
    Ok((master, child))
}

impl Host {
    fn pump(&self, mut master: File) {
        let mut buffer = [0u8; 65536];
        loop {
            match master.read(&mut buffer) {
                Ok(0) => break,
                Ok(read) => self.output(&buffer[..read]),
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                Err(_) => break,
            }
        }
    }

    fn output(&self, bytes: &[u8]) {
        let Ok(mut state) = self.state.lock() else { return };
        #[cfg(windows)]
        self.fresh.store(true, std::sync::atomic::Ordering::SeqCst);
        state.ring_bytes += bytes.len();
        state.ring.push_back(bytes.to_vec());
        while state.ring_bytes > RING_BYTES && state.ring.len() > 1 {
            let Some(old) = state.ring.pop_front() else { break };
            state.ring_bytes -= old.len();
        }
        if let Some((_, controller)) = state.controller.as_mut() {
            if write_data(controller, bytes).is_err() {
                state.controller = None;
                state.alone_since = Instant::now();
            }
        }
    }

    fn serve_controller(self: &Arc<Self>, mut stream: UnixStream) {
        if !peer_is(&stream, self.uid) {
            return;
        }
        let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
        let _ = stream.set_read_timeout(Some(AUTH_WAIT));
        let mut warned = false;
        loop {
            let Ok((kind, payload)) = read_frame(&mut stream) else { return };
            if kind == DATA {
                if !warned {
                    warned = true;
                    let _ = write_control(&mut stream, &json!({"t": "auth-required"}));
                }
                continue;
            }
            let Ok(message) = serde_json::from_slice::<Value>(&payload) else { return };
            let presented = message.get("token").and_then(Value::as_str).unwrap_or_default();
            match control_type(&message) {
                "auth" if same_token(presented, &self.token) => break,
                // A `kill` carrying the token ends the session without its
                // sender becoming the controller: the host says it sent the
                // signal, then reports the end.
                "kill" if same_token(presented, &self.token) => {
                    let sig = self.kill(&message);
                    let _ = write_control(&mut stream, &json!({"t": "signalled", "sig": sig}));
                    self.report_exit(stream);
                    return;
                }
                "kill" if message.get("token").is_none() && self.state.lock().is_ok_and(|state| state.connections == 0) => {
                    self.kill(&message);
                }
                _ => {}
            }
        }
        self.attach_controller(stream);
    }

    fn report_exit(&self, mut stream: UnixStream) {
        let deadline = Instant::now() + KILL_WAIT;
        while Instant::now() < deadline {
            {
                let Ok(mut state) = self.state.lock() else { return };
                if let Some(exit) = state.exited.clone() {
                    let _ = write_control(&mut stream, &exit);
                    state.delivered = true;
                    self.heard.notify_all();
                    return;
                }
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let _ = stream.set_read_timeout(None);
        while read_frame(&mut stream).is_ok() {}
    }

    fn attach_controller(self: &Arc<Self>, mut stream: UnixStream) {
        let _ = stream.set_read_timeout(None);
        let Ok(mut writer) = stream.try_clone() else { return };
        let id = {
            let Ok(mut state) = self.state.lock() else { return };
            let hello = json!({"t": "hello", "replPid": self.child_pid, "version": crate::VERSION});
            let greeted = write_control(&mut writer, &hello)
                .and_then(|()| state.ring.iter().try_for_each(|chunk| write_data(&mut writer, chunk)))
                .and_then(|()| write_control(&mut writer, &json!({"t": "live"})))
                .and_then(|()| write_control(&mut writer, &json!({"t": "ping"})));
            if greeted.is_err() {
                return;
            }
            if let Some(exit) = state.exited.clone() {
                if write_control(&mut writer, &exit).is_ok() {
                    state.delivered = true;
                    self.heard.notify_all();
                }
                return;
            }
            if let Some((_, old)) = state.controller.take() {
                let _ = old.shutdown(std::net::Shutdown::Both);
            }
            state.connections += 1;
            let id = state.connections;
            state.controller = Some((id, writer));
            id
        };
        while let Ok((kind, payload)) = read_frame(&mut stream) {
            if kind == DATA {
                // A console a `kill` closed takes no more input.
                #[cfg(windows)]
                if self.closed.load(std::sync::atomic::Ordering::SeqCst) {
                    continue;
                }
                let mut master = &self.master;
                let _ = master.write_all(&payload);
                continue;
            }
            let Ok(message) = serde_json::from_slice::<Value>(&payload) else { break };
            match control_type(&message) {
                "resize" => self.resize(&message),
                "kill" => {
                    self.kill(&message);
                }
                _ => {}
            }
        }
        if let Ok(mut state) = self.state.lock() {
            if state.controller.as_ref().is_some_and(|(current, _)| *current == id) {
                state.controller = None;
                state.alone_since = Instant::now();
            }
        }
    }

    #[cfg(unix)]
    fn kill(self: &Arc<Self>, message: &Value) -> &'static str {
        let (signal, name) = match message.get("sig").and_then(Value::as_str) {
            Some("SIGKILL") => (libc::SIGKILL, "SIGKILL"),
            _ => (libc::SIGTERM, "SIGTERM"),
        };
        // SAFETY: the pid is this host's own child, the leader of the
        // session's process group.
        unsafe { libc::kill(-(self.child_pid as i32), signal) };
        if signal == libc::SIGTERM {
            let host = self.clone();
            std::thread::spawn(move || {
                std::thread::sleep(host.term_grace);
                let state = host.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                if !state.ended {
                    // SAFETY: `ended` is false under the lock, so the leader
                    // has not been reaped (`wait_session` sets it, under this
                    // lock, before reaping): the pid is still its group's.
                    unsafe { libc::kill(-(host.child_pid as i32), libc::SIGKILL) };
                }
            });
        }
        name
    }

    #[cfg(unix)]
    fn wait_session(&self, child: &mut std::process::Child) -> std::io::Result<std::process::ExitStatus> {
        loop {
            // SAFETY: siginfo_t is plain data; all zeroes is a valid value.
            let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
            // SAFETY: the pid is this host's own child; WNOWAIT leaves it
            // unreaped, and `info` is a valid siginfo_t to fill.
            let waited = unsafe { libc::waitid(libc::P_PID, child.id() as libc::id_t, &mut info, libc::WEXITED | libc::WNOWAIT) };
            if waited == 0 || std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted {
                break;
            }
        }
        self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner).ended = true;
        child.wait()
    }

    #[cfg(windows)]
    fn kill(self: &Arc<Self>, message: &Value) -> &'static str {
        if message.get("sig").and_then(Value::as_str) == Some("SIGKILL") {
            let _ = self.console.kill();
            return "SIGKILL";
        }
        self.closed.store(true, std::sync::atomic::Ordering::SeqCst);
        self.console.close();
        let console = self.console.clone();
        std::thread::spawn(move || {
            std::thread::sleep(CLOSE_GRACE);
            if matches!(console.try_wait(), Ok(None)) {
                let _ = console.kill();
            }
        });
        "SIGTERM"
    }

    fn resize(&self, message: &Value) {
        let dimension = |key: &str| {
            message.get(key).and_then(Value::as_u64).filter(|value| (1..=1000).contains(value)).map(|value| value as u16)
        };
        if let (Some(cols), Some(rows)) = (dimension("cols"), dimension("rows")) {
            #[cfg(unix)]
            {
                let size = libc::winsize { ws_row: rows, ws_col: cols, ws_xpixel: 0, ws_ypixel: 0 };
                // SAFETY: the master descriptor stays open for the host's life.
                unsafe { libc::ioctl(self.master.as_raw_fd(), libc::TIOCSWINSZ, &size) };
            }
            #[cfg(windows)]
            if !self.closed.load(std::sync::atomic::Ordering::SeqCst) {
                let _ = self.console.resize(cols, rows);
            }
        }
    }

    #[cfg(unix)]
    fn watch_parent(&self, parent: libc::pid_t) {
        loop {
            std::thread::sleep(WATCHDOG_TICK);
            // SAFETY: getppid has no preconditions and cannot fail.
            let now_parent = unsafe { libc::getppid() };
            let abandoned = now_parent != parent
                && self.state.lock().is_ok_and(|state| {
                    state.controller.is_none() && state.exited.is_none() && state.alone_since.elapsed() >= ORPHAN_LIMIT
                });
            if !abandoned {
                continue;
            }
            if let Ok(mut file) = std::fs::OpenOptions::new()
                .append(true)
                .create(true)
                .mode(0o600)
                .custom_flags(crate::platform::O_NOFOLLOW)
                .open(breadcrumb_path(&self.socket))
            {
                let _ = writeln!(
                    file,
                    "{} orphan watchdog: ppid {parent}\u{2192}{now_parent}, no client for {}ms",
                    crate::transcript::now_iso(),
                    ORPHAN_LIMIT.as_millis()
                );
            }
            // SAFETY: the pid is this host's own unreaped child, the leader
            // of the session's process group.
            unsafe { libc::kill(-(self.child_pid as i32), libc::SIGHUP) };
            let _ = std::fs::remove_file(&self.socket);
            std::process::exit(1);
        }
    }
}

pub(crate) fn same_token(given: &str, token: &str) -> bool {
    let (a, b) = (given.as_bytes(), token.as_bytes());
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

#[cfg(any(target_os = "macos", target_os = "ios", target_os = "freebsd", target_os = "openbsd", target_os = "netbsd", target_os = "dragonfly"))]
pub(crate) fn peer_is(stream: &UnixStream, uid: u32) -> bool {
    let mut peer: libc::uid_t = 0;
    let mut gid: libc::gid_t = 0;
    // SAFETY: both out-pointers are valid for the call.
    (unsafe { libc::getpeereid(stream.as_raw_fd(), &mut peer, &mut gid) } == 0) && peer == uid
}

#[cfg(target_os = "linux")]
pub(crate) fn peer_is(stream: &UnixStream, uid: u32) -> bool {
    let mut cred = libc::ucred { pid: 0, uid: 0, gid: 0 };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: `cred` and `len` describe a buffer of the right size.
    let ok = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&mut cred as *mut libc::ucred).cast(),
            &mut len,
        )
    } == 0;
    ok && cred.uid == uid
}

#[cfg(windows)]
pub(crate) fn peer_is(_stream: &UnixStream, _uid: u32) -> bool {
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_match_the_reference_layout() {
        let mut buffer = Vec::new();
        write_control(&mut buffer, &json!({"t": "pong"})).unwrap();
        write_frame(&mut buffer, DATA, b"").unwrap();
        assert_eq!(&buffer[..5], &[0, 0, 0, 12, CONTROL]);
        let mut reader = buffer.as_slice();
        assert_eq!(read_frame(&mut reader).unwrap(), (CONTROL, b"{\"t\":\"pong\"}".to_vec()));
        assert_eq!(read_frame(&mut reader).unwrap(), (DATA, Vec::new()));
    }

    #[test]
    fn oversized_and_unknown_frames_are_refused() {
        let mut big = ((MAX_PAYLOAD + 1) as u32).to_be_bytes().to_vec();
        big.push(DATA);
        assert!(read_frame(&mut big.as_slice()).is_err());
        assert!(read_frame(&mut [0u8, 0, 0, 0, 7].as_slice()).is_err());
    }

    #[test]
    fn large_output_splits_into_legal_frames() {
        let mut buffer = Vec::new();
        write_data(&mut buffer, &vec![b'x'; MAX_PAYLOAD + 10]).unwrap();
        let mut reader = buffer.as_slice();
        assert_eq!(read_frame(&mut reader).unwrap().1.len(), MAX_PAYLOAD);
        assert_eq!(read_frame(&mut reader).unwrap().1.len(), 10);
    }

    #[test]
    fn tokens_compare_whole() {
        assert!(same_token("abc", "abc"));
        assert!(!same_token("abd", "abc"));
        assert!(!same_token("ab", "abc"));
    }

    #[cfg(unix)]
    #[test]
    fn a_stop_returns_once_signalled_and_a_session_ignoring_sigterm_is_killed() {
        let root = std::env::temp_dir().join(format!("bh-{}", uuid::Uuid::new_v4().simple()));
        let namespace = root.join("ns");
        std::fs::create_dir_all(&namespace).unwrap();
        for dir in [&root, &namespace] {
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        let socket = namespace.join("h.sock");
        let script = "trap '' TERM; echo ready; while :; do sleep 1; done".to_string();
        let (master, mut child) = spawn("/bin/sh", &["-c".to_string(), script], 80, 24).unwrap();
        let token = "t".repeat(40);
        let host = Arc::new(Host {
            token: token.clone(),
            uid: crate::platform::getuid().unwrap_or(0),
            socket: socket.clone(),
            master,
            child_pid: child.id(),
            term_grace: Duration::from_secs(1),
            state: Mutex::new(State {
                ring: VecDeque::new(),
                ring_bytes: 0,
                controller: None,
                connections: 0,
                alone_since: Instant::now(),
                exited: None,
                delivered: false,
                ended: false,
            }),
            heard: Condvar::new(),
        });
        let reader = host.clone();
        let output = reader.master.try_clone().unwrap();
        std::thread::spawn(move || reader.pump(output));
        let listener = bind(&socket).unwrap();
        let accepter = host.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let host = accepter.clone();
                std::thread::spawn(move || host.serve_controller(stream));
            }
        });
        let ready = || host.state.lock().unwrap().ring.iter().any(|chunk| String::from_utf8_lossy(chunk).contains("ready"));
        let started = Instant::now();
        while !ready() && started.elapsed() < Duration::from_secs(10) {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(ready(), "the session never started");
        let (done, ended) = std::sync::mpsc::channel();
        let waiter = host.clone();
        let pid = child.id() as i32;
        std::thread::spawn(move || {
            let _ = done.send(waiter.wait_session(&mut child));
        });

        assert!(!end_host(&socket, &"x".repeat(40)), "a wrong token is never taken");
        assert!(matches!(ended.try_recv(), Err(std::sync::mpsc::TryRecvError::Empty)), "a wrong token ended the session");
        let asked = Instant::now();
        assert!(end_host(&socket, &token));
        let took = asked.elapsed();
        assert!(took < Duration::from_millis(700), "{took:?}");

        let status = match ended.recv_timeout(Duration::from_secs(5)) {
            Ok(status) => status.unwrap(),
            Err(_) => {
                // SAFETY: the test's own unreaped child leads its group.
                unsafe { libc::kill(-pid, libc::SIGKILL) };
                panic!("the session outlived its SIGTERM grace");
            }
        };
        assert_eq!(status.signal(), Some(libc::SIGKILL));
        let _ = std::fs::remove_dir_all(&root);
    }
}
