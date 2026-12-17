//! Network bridge for the Linux (bubblewrap) sandbox.
//!
//! A command in bubblewrap runs with `--unshare-net`, so it cannot reach the
//! filtering proxy on the host's loopback. Host-side `socat` processes listen
//! on Unix sockets in the temp folder and forward to the proxy's TCP ports;
//! the sockets are bind-mounted into the sandbox, where a second pair of
//! `socat` listeners on loopback ports 3128 (HTTP) and 1080 (SOCKS) forwards
//! back over them before the command itself runs.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, OnceLock};

/// Loopback port inside the sandbox that forwards to the HTTP proxy.
pub(crate) const HTTP_PORT: u16 = 3128;
/// Loopback port inside the sandbox that forwards to the SOCKS proxy.
pub(crate) const SOCKS_PORT: u16 = 1080;

const ATTEMPTS: u64 = 5;
const LISTEN_OPTIONS: &str = "fork,reuseaddr,nodelay,backlog=4096";
const UPSTREAM_OPTIONS: &str = "nodelay,keepalive,keepidle=10,keepintvl=5,keepcnt=3";

/// Shell lines that hold the command back until both inner listeners are up
/// (or 30 seconds pass), then clear the helper variables.
const WAIT_FOR_LISTENERS: [&str; 15] = [
    "_srt_since=",
    "while [ -r /proc/net/sockstat ] && kill -0 \"$_srt_http\" \"$_srt_socks\" 2>/dev/null; do",
    "  _srt_up=0",
    "  for _srt_counts in /proc/net/sockstat /proc/net/sockstat6; do",
    "    [ -r \"$_srt_counts\" ] || continue",
    "    while read -r _srt_kind _srt_skip _srt_inuse _srt_skip; do",
    "      case \"$_srt_kind\" in TCP: | TCP6:) _srt_up=$((_srt_up + _srt_inuse)); break ;; esac",
    "    done < \"$_srt_counts\"",
    "  done",
    "  [ \"$_srt_up\" -lt 2 ] || break",
    "  read -r _srt_now _srt_skip 2>/dev/null < /proc/uptime || break",
    "  _srt_now=1${_srt_now%.*}${_srt_now#*.}",
    "  [ \"$((_srt_now - ${_srt_since:=$_srt_now}))\" -lt 30 ] || break",
    "done",
    "unset _srt_since _srt_now _srt_up _srt_counts _srt_kind _srt_skip _srt_inuse _srt_http _srt_socks _srt_sock",
];

/// The host side of a running bridge: the socket paths bound into every
/// sandboxed command and the `socat` used on both sides.
#[derive(Debug)]
pub struct Sockets {
    pub(crate) http: PathBuf,
    pub(crate) socks: PathBuf,
    pub(crate) socat: String,
    http_missing: String,
    socks_missing: String,
}

impl Sockets {
    pub(crate) fn new(http: PathBuf, socks: PathBuf, socat: String) -> Sockets {
        let missing = |kind: &str, path: &Path| {
            format!("Linux {kind} bridge socket does not exist: {}. The bridge process may have died. Try reinitializing the sandbox.", path.display())
        };
        Sockets { http_missing: missing("HTTP", &http), socks_missing: missing("SOCKS", &socks), http, socks, socat }
    }

    /// Why a command cannot be bridged, when a socket has gone away.
    pub(crate) fn missing(&self) -> Option<&str> {
        if !self.http.exists() {
            return Some(&self.http_missing);
        }
        if !self.socks.exists() {
            return Some(&self.socks_missing);
        }
        None
    }

    /// The bubblewrap arguments that expose the sockets inside the sandbox.
    pub(crate) fn bind_args(&self) -> Vec<String> {
        let bind = |path: &Path| {
            let text = path.to_string_lossy().into_owned();
            ["--bind".to_string(), text.clone(), text]
        };
        let mut args = bind(&self.http).to_vec();
        if self.socks != self.http {
            args.extend(bind(&self.socks));
        }
        args
    }

    /// What runs after bubblewrap's `--`: the inner listeners, then the
    /// command (through the unix-socket filter when `seccomp` is given).
    pub(crate) fn inner(&self, seccomp: Option<String>) -> Inner {
        Inner {
            http: self.http.to_string_lossy().into_owned(),
            socks: self.socks.to_string_lossy().into_owned(),
            socat: self.socat.clone(),
            seccomp,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Inner {
    http: String,
    socks: String,
    socat: String,
    seccomp: Option<String>,
}

impl Inner {
    /// Rewrites a shell invocation so the bridge starts first inside the
    /// sandbox's network namespace.
    pub(crate) fn argv(&self, shell_argv: &[OsString]) -> Vec<OsString> {
        let (shell, command) = match shell_argv {
            [shell, flag, command] if flag == "-c" => (shell.to_string_lossy().into_owned(), command.to_string_lossy().into_owned()),
            _ => {
                let words: Vec<String> = shell_argv.iter().map(|arg| arg.to_string_lossy().into_owned()).collect();
                let shell = crate::platform::which("bash").map(|path| path.to_string_lossy().into_owned()).unwrap_or_else(|| "bash".to_string());
                (shell, quote(words.as_slice()))
            }
        };
        let script = script(&self.http, &self.socks, &command, self.seccomp.as_deref(), &shell, &self.socat);
        vec![shell.into(), "-c".into(), script.into()]
    }
}

/// POSIX-shell quoting, one word per argument, joined by spaces.
pub(crate) fn quote<S: AsRef<str>>(words: &[S]) -> String {
    words
        .iter()
        .map(|word| {
            let word = word.as_ref();
            if word.is_empty() {
                "''".to_string()
            } else if plain(word) {
                word.to_string()
            } else {
                format!("'{}'", word.replace('\'', "'\"'\"'"))
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn plain(word: &str) -> bool {
    let mut chars = word.chars();
    let first = chars.next().is_some_and(|c| c.is_ascii_alphanumeric() || "_./:@+,-".contains(c));
    first && chars.all(|c| c.is_ascii_alphanumeric() || "_./:=@+,-".contains(c))
}

/// The prefix that starts a command through the unix-socket filter helper.
pub(crate) fn seccomp_prefix(helper: &Path, allow_nested_userns: bool) -> String {
    let nested = if allow_nested_userns { "1" } else { "0" };
    format!("SRT_ALLOW_NESTED_USERNS={nested} ARGV0={} {} ", quote(&[super::seccomp::ARGV0]), quote(&[helper.to_string_lossy()]))
}

/// The `-c` script for the sandbox's shell: start both inner listeners,
/// stop them when the command ends, wait until they listen, then run it.
pub(crate) fn script(http: &str, socks: &str, command: &str, seccomp: Option<&str>, shell: &str, socat: &str) -> String {
    let socat = quote(&[socat]);
    let listen = |port: u16, socket: &str| {
        format!(
            "_srt_sock={}; [ -S \"$_srt_sock\" ] || _srt_sock=/proc/no-socket\n{{ {socat} TCP6-LISTEN:{port},ipv6only=0,{LISTEN_OPTIONS} \"UNIX-CONNECT:$_srt_sock\" || exec {socat} TCP4-LISTEN:{port},{LISTEN_OPTIONS} \"UNIX-CONNECT:$_srt_sock\"; }} >/dev/null 2>&1 &",
            quote(&[socket])
        )
    };
    let mut lines = vec![
        listen(HTTP_PORT, http),
        "_srt_http=$!".to_string(),
        listen(SOCKS_PORT, socks),
        "_srt_socks=$!".to_string(),
        "trap 'rc=$?; kill %1 %2 2>/dev/null; exit $rc' EXIT".to_string(),
    ];
    lines.extend(WAIT_FOR_LISTENERS.iter().map(|line| line.to_string()));
    lines.push(match seccomp {
        Some(prefix) => format!("{prefix}{}", quote(&[shell, "-c", command])),
        None => format!("eval {}", quote(&[command])),
    });
    format!("{shell} -c {}", quote(&[lines.join("\n")]))
}

pub(super) fn socat_failure() -> Option<&'static str> {
    static FAILURE: LazyLock<Option<String>> = LazyLock::new(|| {
        let setting = super::programs::SOCAT.setting();
        super::programs::SOCAT.find(setting.as_deref()).is_none().then(|| match setting {
            Some(path) => format!("socat not executable at {path}"),
            None => "socat not installed".into(),
        })
    });
    FAILURE.as_deref()
}

static BRIDGE: OnceLock<Result<Sockets, String>> = OnceLock::new();

/// Starts the host side once per session, forwarding to the proxy ports.
pub(crate) fn ensure(http_port: u16, socks_port: u16) -> Result<&'static Sockets, &'static str> {
    BRIDGE
        .get_or_init(|| {
            let started = start(http_port, socks_port);
            if let Err(reason) = &started {
                crate::skills::debug_log_line(&format!("Failed to initialize sandbox: {reason}"));
            }
            started
        })
        .as_ref()
        .map_err(String::as_str)
}

/// The refusal for a command that needs a bridge that would not start.
pub(crate) fn refusal(reason: &'static str, required: bool) -> &'static str {
    static REQUIRED: OnceLock<String> = OnceLock::new();
    static ENABLED: OnceLock<String> = OnceLock::new();
    if required {
        REQUIRED.get_or_init(|| format!("Sandbox is required but failed to initialize: {reason}. Restart to retry. Running it outside the sandbox (dangerouslyDisableSandbox) is not allowed either."))
    } else {
        ENABLED.get_or_init(|| format!("Sandbox is enabled but failed to initialize: {reason}. Until the sandbox can start, commands that would run in it are refused."))
    }
}

#[cfg(unix)]
mod host {
    use std::path::{Path, PathBuf};
    use std::process::Stdio;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex, PoisonError};

    pub(super) struct Running {
        pid: u32,
        alive: Arc<AtomicBool>,
    }

    impl Running {
        pub(super) fn alive(&self) -> bool {
            self.alive.load(Ordering::SeqCst)
        }

        pub(super) fn terminate(&self) {
            if self.alive() {
                // SAFETY: signalling a child process this module started and has not reaped.
                unsafe {
                    libc::kill(self.pid as libc::pid_t, libc::SIGTERM);
                }
            }
        }
    }

    struct Owned {
        running: Vec<Running>,
        sockets: Vec<PathBuf>,
    }

    static OWNED: Mutex<Owned> = Mutex::new(Owned { running: Vec::new(), sockets: Vec::new() });

    fn signal_name(signal: i32) -> String {
        let name = match signal {
            libc::SIGHUP => "SIGHUP",
            libc::SIGINT => "SIGINT",
            libc::SIGQUIT => "SIGQUIT",
            libc::SIGILL => "SIGILL",
            libc::SIGTRAP => "SIGTRAP",
            libc::SIGABRT => "SIGABRT",
            libc::SIGBUS => "SIGBUS",
            libc::SIGFPE => "SIGFPE",
            libc::SIGKILL => "SIGKILL",
            libc::SIGUSR1 => "SIGUSR1",
            libc::SIGSEGV => "SIGSEGV",
            libc::SIGUSR2 => "SIGUSR2",
            libc::SIGPIPE => "SIGPIPE",
            libc::SIGALRM => "SIGALRM",
            libc::SIGTERM => "SIGTERM",
            _ => return signal.to_string(),
        };
        name.to_string()
    }

    pub(super) fn spawn(kind: &'static str, socat: &str, socket: &Path, port: u16) -> Option<Running> {
        use std::os::unix::process::ExitStatusExt;
        let args = [format!("UNIX-LISTEN:{},fork,reuseaddr", socket.display()), format!("TCP:localhost:{port},{}", super::UPSTREAM_OPTIONS)];
        crate::skills::debug_log_line(&format!("Starting {kind} bridge: {socat} {}", args.join(" ")));
        let mut command = crate::platform::command(socat);
        command.args(&args).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
        super::super::helper_env::scrub(&mut command);
        let mut child = match command.spawn() {
            Ok(child) => child,
            Err(error) => {
                crate::skills::debug_log_at("ERROR", &format!("{kind} bridge process error: {error}"));
                return None;
            }
        };
        let running = Running { pid: child.id(), alive: Arc::new(AtomicBool::new(true)) };
        let alive = running.alive.clone();
        let watcher = std::thread::Builder::new().name(format!("sandbox-{}-bridge", kind.to_ascii_lowercase())).spawn(move || {
            let status = child.wait();
            alive.store(false, Ordering::SeqCst);
            if let Ok(status) = status {
                let code = status.code().map_or_else(|| "null".to_string(), |code| code.to_string());
                let signal = status.signal().map_or_else(|| "null".to_string(), signal_name);
                let message = format!("{kind} bridge process exited with code {code}, signal {signal}");
                if status.code() == Some(0) {
                    crate::skills::debug_log_line(&message);
                } else {
                    crate::skills::debug_log_at("ERROR", &message);
                }
            }
        });
        if let Err(error) = watcher {
            running.terminate();
            crate::skills::debug_log_at("ERROR", &format!("{kind} bridge process error: {error}"));
            return None;
        }
        Some(running)
    }

    /// Keeps the bridge until this process exits, then stops it and
    /// removes its sockets.
    pub(super) fn own(running: Vec<Running>, sockets: Vec<PathBuf>) {
        extern "C" fn clean_up() {
            let owned = OWNED.lock().unwrap_or_else(PoisonError::into_inner);
            for running in &owned.running {
                running.terminate();
            }
            for socket in &owned.sockets {
                let _ = std::fs::remove_file(socket);
            }
        }
        let mut owned = OWNED.lock().unwrap_or_else(PoisonError::into_inner);
        owned.running.extend(running);
        for socket in sockets {
            if !owned.sockets.contains(&socket) {
                owned.sockets.push(socket);
            }
        }
        static ONCE: std::sync::Once = std::sync::Once::new();
        // SAFETY: `clean_up` is a plain `extern "C"` function with no arguments.
        ONCE.call_once(|| unsafe {
            libc::atexit(clean_up);
        });
    }
}

#[cfg(unix)]
fn start(http_port: u16, socks_port: u16) -> Result<Sockets, String> {
    let socat = super::programs::SOCAT.configured().and_then(|path| path.into_os_string().into_string().ok())
        .ok_or_else(|| "socat not installed".to_string())?;
    let hex = super::proxy::random_hex(8).ok_or_else(|| "Failed to start HTTP bridge process".to_string())?;
    let dir = crate::runtime_env::temp_dir();
    let http = dir.join(format!("claude-http-{hex}.sock"));
    let http_bridge = host::spawn("HTTP", &socat, &http, http_port).ok_or_else(|| "Failed to start HTTP bridge process".to_string())?;
    let (socks, socks_bridge) = if socks_port == http_port {
        (http.clone(), None)
    } else {
        let socks = dir.join(format!("claude-socks-{hex}.sock"));
        match host::spawn("SOCKS", &socat, &socks, socks_port) {
            Some(bridge) => (socks, Some(bridge)),
            None => {
                http_bridge.terminate();
                return Err("Failed to start SOCKS bridge process".to_string());
            }
        }
    };
    let running: Vec<host::Running> = std::iter::once(http_bridge).chain(socks_bridge).collect();
    let stop = |running: &[host::Running]| running.iter().for_each(host::Running::terminate);
    for attempt in 0..ATTEMPTS {
        if running.iter().any(|bridge| !bridge.alive()) {
            stop(&running);
            return Err("Linux bridge process died unexpectedly".to_string());
        }
        if http.exists() && socks.exists() {
            crate::skills::debug_log_line(&format!("Linux bridges ready after {} attempts", attempt + 1));
            break;
        }
        if attempt == ATTEMPTS - 1 {
            stop(&running);
            return Err(format!("Failed to create bridge sockets after {ATTEMPTS} attempts"));
        }
        std::thread::sleep(std::time::Duration::from_millis(attempt * 100));
    }
    host::own(running, vec![http.clone(), socks.clone()]);
    Ok(Sockets::new(http, socks, socat))
}

#[cfg(not(unix))]
fn start(_http_port: u16, _socks_port: u16) -> Result<Sockets, String> {
    Err("Failed to start HTTP bridge process".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quoting_leaves_plain_words_and_single_quotes_the_rest() {
        assert_eq!(quote(&["/tmp/claude-http-0a.sock"]), "/tmp/claude-http-0a.sock");
        assert_eq!(quote(&["a=b", "=a"]), "a=b '=a'");
        assert_eq!(quote(&[""]), "''");
        assert_eq!(quote(&["it's here"]), "'it'\"'\"'s here'");
        assert_eq!(quote(&["/bin/bash", "-c", "echo hi"]), "/bin/bash -c 'echo hi'");
    }

    #[test]
    fn the_inner_script_starts_both_listeners_before_the_command() {
        let script = script("/tmp/h.sock", "/tmp/s.sock", "curl example.com", None, "/bin/bash", "socat");
        let body = [
            "_srt_sock=/tmp/h.sock; [ -S \"$_srt_sock\" ] || _srt_sock=/proc/no-socket",
            "{ socat TCP6-LISTEN:3128,ipv6only=0,fork,reuseaddr,nodelay,backlog=4096 \"UNIX-CONNECT:$_srt_sock\" || exec socat TCP4-LISTEN:3128,fork,reuseaddr,nodelay,backlog=4096 \"UNIX-CONNECT:$_srt_sock\"; } >/dev/null 2>&1 &",
            "_srt_http=$!",
            "_srt_sock=/tmp/s.sock; [ -S \"$_srt_sock\" ] || _srt_sock=/proc/no-socket",
            "{ socat TCP6-LISTEN:1080,ipv6only=0,fork,reuseaddr,nodelay,backlog=4096 \"UNIX-CONNECT:$_srt_sock\" || exec socat TCP4-LISTEN:1080,fork,reuseaddr,nodelay,backlog=4096 \"UNIX-CONNECT:$_srt_sock\"; } >/dev/null 2>&1 &",
            "_srt_socks=$!",
            "trap 'rc=$?; kill %1 %2 2>/dev/null; exit $rc' EXIT",
            "_srt_since=",
            "while [ -r /proc/net/sockstat ] && kill -0 \"$_srt_http\" \"$_srt_socks\" 2>/dev/null; do",
            "  _srt_up=0",
            "  for _srt_counts in /proc/net/sockstat /proc/net/sockstat6; do",
            "    [ -r \"$_srt_counts\" ] || continue",
            "    while read -r _srt_kind _srt_skip _srt_inuse _srt_skip; do",
            "      case \"$_srt_kind\" in TCP: | TCP6:) _srt_up=$((_srt_up + _srt_inuse)); break ;; esac",
            "    done < \"$_srt_counts\"",
            "  done",
            "  [ \"$_srt_up\" -lt 2 ] || break",
            "  read -r _srt_now _srt_skip 2>/dev/null < /proc/uptime || break",
            "  _srt_now=1${_srt_now%.*}${_srt_now#*.}",
            "  [ \"$((_srt_now - ${_srt_since:=$_srt_now}))\" -lt 30 ] || break",
            "done",
            "unset _srt_since _srt_now _srt_up _srt_counts _srt_kind _srt_skip _srt_inuse _srt_http _srt_socks _srt_sock",
            "eval 'curl example.com'",
        ]
        .join("\n");
        assert_eq!(script, format!("/bin/bash -c {}", quote(&[body])));
    }

    #[test]
    fn behind_the_unix_socket_filter_only_the_command_is_filtered() {
        let prefix = seccomp_prefix(Path::new("/opt/claude"), false);
        assert_eq!(prefix, "SRT_ALLOW_NESTED_USERNS=0 ARGV0=apply-seccomp /opt/claude ");
        assert_eq!(seccomp_prefix(Path::new("/opt/my claude"), true), "SRT_ALLOW_NESTED_USERNS=1 ARGV0=apply-seccomp '/opt/my claude' ");
        let script = script("/tmp/h.sock", "/tmp/h.sock", "echo 'hi'", Some(&prefix), "/bin/bash", "/usr/bin/socat");
        let inner = script.strip_prefix("/bin/bash -c '").and_then(|rest| rest.strip_suffix('\'')).unwrap().replace("'\"'\"'", "'");
        let lines: Vec<&str> = inner.lines().collect();
        assert_eq!(lines[0], "_srt_sock=/tmp/h.sock; [ -S \"$_srt_sock\" ] || _srt_sock=/proc/no-socket");
        assert!(lines[1].starts_with("{ /usr/bin/socat TCP6-LISTEN:3128,"), "{inner}");
        assert_eq!(lines[3], lines[0], "a shared proxy port bridges both listeners over one socket");
        assert_eq!(lines.last().copied(), Some("SRT_ALLOW_NESTED_USERNS=0 ARGV0=apply-seccomp /opt/claude /bin/bash -c 'echo '\"'\"'hi'\"'\"''"));
    }

    #[test]
    fn the_inner_argv_wraps_a_shell_invocation_in_a_second_shell() {
        let inner = Sockets::new("/tmp/h.sock".into(), "/tmp/s.sock".into(), "socat".into()).inner(None);
        let argv = inner.argv(&["/bin/zsh".into(), "-c".into(), "ls".into()]);
        assert_eq!(argv[..2], [OsString::from("/bin/zsh"), OsString::from("-c")]);
        assert_eq!(argv[2], OsString::from(script("/tmp/h.sock", "/tmp/s.sock", "ls", None, "/bin/zsh", "socat")));
        assert_eq!(argv.len(), 3);
    }

    #[test]
    fn a_vanished_socket_names_itself() {
        let dir = std::env::temp_dir().join(format!("bridge-missing-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let http = dir.join("claude-http-00.sock");
        let socks = dir.join("claude-socks-00.sock");
        let sockets = Sockets::new(http.clone(), socks.clone(), "socat".into());
        assert_eq!(
            sockets.missing(),
            Some(format!("Linux HTTP bridge socket does not exist: {}. The bridge process may have died. Try reinitializing the sandbox.", http.display()).as_str())
        );
        std::fs::write(&http, "").unwrap();
        assert_eq!(
            sockets.missing(),
            Some(format!("Linux SOCKS bridge socket does not exist: {}. The bridge process may have died. Try reinitializing the sandbox.", socks.display()).as_str())
        );
        std::fs::write(&socks, "").unwrap();
        assert_eq!(sockets.missing(), None);
        let h = http.to_string_lossy().into_owned();
        let s = socks.to_string_lossy().into_owned();
        assert_eq!(sockets.bind_args(), vec!["--bind", h.as_str(), h.as_str(), "--bind", s.as_str(), s.as_str()]);
        let shared = Sockets::new(http.clone(), http.clone(), "socat".into());
        assert_eq!(shared.bind_args(), vec!["--bind", h.as_str(), h.as_str()], "one socket is bound once");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
