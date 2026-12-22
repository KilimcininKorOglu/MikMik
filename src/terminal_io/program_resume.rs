use std::fmt::Write as _;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::Engine;
use sha2::{Digest, Sha256};

pub const TOKEN_ENV: &str = "OSC7577_TOKEN";
const INTRODUCER: &str = "\x1b]7577;";
const TERMINATOR: &str = super::ST;
const MAC_BYTES: usize = 5 + 64;
pub const MAX_SEQUENCE_BYTES: usize = 2048;
pub const MAX_ARGV: usize = 64;
const RECHECK: Duration = Duration::from_secs(1);

pub fn valid_token(token: &str) -> bool {
    (22..=64).contains(&token.len()) && token.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
}

fn has_control(text: &str) -> bool {
    text.chars().any(|c| c <= '\u{1f}' || ('\u{7f}'..='\u{9f}').contains(&c))
}

pub fn is_absolute(path: &str, windows: bool) -> bool {
    if !windows {
        return path.starts_with('/');
    }
    let bytes = path.as_bytes();
    let drive = bytes.len() >= 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' && matches!(bytes[2], b'\\' | b'/');
    drive || (path.len() > 2 && path.starts_with(r"\\"))
}

fn bare_command(name: &str) -> bool {
    !name.is_empty() && !name.contains(['/', '\\', ':']) && !name.starts_with('-') && name != "." && name != ".."
}

pub fn valid_program(program: &str, windows: bool) -> bool {
    !program.is_empty() && !has_control(program) && (is_absolute(program, windows) || bare_command(program))
}

fn encode(text: &str, out: &mut String) {
    base64::engine::general_purpose::STANDARD.encode_string(text, out);
}

fn sign(body: &str, token: &str) -> Option<String> {
    if INTRODUCER.len() + body.len() + MAC_BYTES + TERMINATOR.len() > MAX_SEQUENCE_BYTES {
        return None;
    }
    let digest = Sha256::new().chain_update(body).chain_update(b":").chain_update(token).finalize();
    let mut sequence = String::with_capacity(INTRODUCER.len() + body.len() + MAC_BYTES + TERMINATOR.len());
    sequence.push_str(INTRODUCER);
    sequence.push_str(body);
    sequence.push_str(":mac=");
    for byte in digest {
        let _ = write!(sequence, "{byte:02x}");
    }
    sequence.push_str(TERMINATOR);
    Some(sequence)
}

pub fn format_report<S: AsRef<str>>(token: &str, pid: u32, time: u64, argv: &[S], cwd: Option<&str>) -> Option<String> {
    let windows = cfg!(windows);
    if pid == 0 || time == 0 || argv.is_empty() || argv.len() > MAX_ARGV || !valid_program(argv[0].as_ref(), windows) {
        return None;
    }
    if argv.iter().any(|arg| has_control(arg.as_ref())) || cwd.is_some_and(|cwd| has_control(cwd) || !is_absolute(cwd, windows)) {
        return None;
    }
    let mut body = format!("pid={pid}:time={time}:argv=");
    for (index, arg) in argv.iter().enumerate() {
        if index > 0 {
            body.push(',');
        }
        encode(arg.as_ref(), &mut body);
    }
    if let Some(cwd) = cwd {
        body.push_str(":cwd=");
        encode(cwd, &mut body);
    }
    sign(&body, token)
}

pub fn format_clear(token: &str, pid: u32, time: u64) -> Option<String> {
    if pid == 0 || time == 0 {
        return None;
    }
    sign(&format!("pid={pid}:time={time}:clear=1"), token)
}

fn resume_flags(launch_flags: &str) -> Vec<&str> {
    let tokens: Vec<&str> = launch_flags.split(' ').filter(|token| !token.is_empty() && !matches!(*token, "-p" | "--print")).collect();
    let secret = |token: &str| crate::agentview::contains_secret(token) || token.split_once("://").is_some_and(|(_, rest)| rest.split('/').next().is_some_and(|authority| authority.contains('@')));
    if tokens.iter().any(|token| secret(token)) {
        return Vec::new();
    }
    tokens
}

pub fn build_resume_argv(program: &str, launch_flags: &str, session_id: Option<&str>) -> Vec<String> {
    let mut argv = vec![program.to_string()];
    argv.extend(resume_flags(launch_flags).into_iter().map(str::to_string));
    if let Some(id) = session_id {
        argv.extend(["--resume".to_string(), id.to_string()]);
    }
    argv
}

pub fn program_for(arg0: Option<&str>, windows: bool, exe: impl FnOnce() -> Option<PathBuf>) -> String {
    match arg0 {
        Some(arg0) if valid_program(arg0, windows) && is_absolute(arg0, windows) => arg0.to_string(),
        Some(arg0) if arg0.contains(['/', '\\']) => exe()
            .and_then(|exe| exe.to_str().map(str::to_string))
            .filter(|exe| valid_program(exe, windows) && is_absolute(exe, windows))
            .unwrap_or_else(|| "claude".to_string()),
        Some("mikmik") => "mikmik".to_string(),
        _ => "claude".to_string(),
    }
}

pub struct Stamp<'a> {
    pub token: &'a str,
    pub pid: u32,
    pub time: u64,
}

impl<'a> Stamp<'a> {
    fn now(token: &'a str) -> Option<Self> {
        let time = SystemTime::now().duration_since(UNIX_EPOCH).ok()?.as_secs();
        (time > 0).then(|| Stamp { token, pid: std::process::id(), time })
    }
}

pub type Command = (Vec<String>, String);

#[derive(Debug, Default)]
pub struct Reporter {
    held: Option<Command>,
    disposed: bool,
}

impl Reporter {
    pub const fn new() -> Self {
        Reporter { held: None, disposed: false }
    }

    pub fn report(&mut self, stamp: &Stamp<'_>, command: Option<Command>) -> String {
        if self.disposed || (command.is_some() && command == self.held) {
            return String::new();
        }
        match command.as_ref().and_then(|(argv, cwd)| format_report(stamp.token, stamp.pid, stamp.time, argv, Some(cwd))) {
            Some(sequence) => {
                self.held = command;
                sequence
            }
            None => self.clear(stamp),
        }
    }

    pub fn resend(&mut self, stamp: &Stamp<'_>) -> String {
        if self.disposed {
            return String::new();
        }
        let held = self.held.take();
        self.report(stamp, held)
    }

    pub fn clear_on_user_exit(&mut self, stamp: &Stamp<'_>) -> String {
        if self.disposed {
            return String::new();
        }
        self.disposed = true;
        self.clear(stamp)
    }

    pub fn dispose_without_clear(&mut self) {
        self.disposed = true;
    }

    fn clear(&mut self, stamp: &Stamp<'_>) -> String {
        if self.held.take().is_none() {
            return String::new();
        }
        format_clear(stamp.token, stamp.pid, stamp.time).unwrap_or_default()
    }
}

pub struct Source<'a> {
    pub session_id: Option<&'a str>,
    pub prompted: bool,
    pub cwd: &'a Path,
}

struct Seen {
    session_id: Option<String>,
    prompted: bool,
    cwd: PathBuf,
    on_disk: bool,
    at: Instant,
}

impl Seen {
    fn covers(&self, source: &Source<'_>) -> bool {
        self.session_id.as_deref() == source.session_id
            && self.prompted == source.prompted
            && self.cwd == source.cwd
            && (self.on_disk || !self.prompted || self.at.elapsed() < RECHECK)
    }
}

struct Launch {
    program: String,
    flags: &'static str,
}

struct State {
    reporter: Reporter,
    launch: Option<Launch>,
    seen: Option<Seen>,
}

impl State {
    const fn new() -> Self {
        State { reporter: Reporter::new(), launch: None, seen: None }
    }
}

static TOKEN: Mutex<Option<String>> = Mutex::new(None);
static ARMED: AtomicBool = AtomicBool::new(false);
static STATE: Mutex<State> = Mutex::new(State::new());

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|error| error.into_inner())
}

pub fn capture_token() {
    let Some(raw) = std::env::var_os(TOKEN_ENV) else {
        return;
    };
    std::env::remove_var(TOKEN_ENV);
    *lock(&TOKEN) = raw.to_str().filter(|token| valid_token(token)).map(str::to_string);
}

pub fn armed() -> bool {
    ARMED.load(Ordering::Relaxed)
}

pub fn start() {
    use std::io::IsTerminal;
    if lock(&TOKEN).is_none() || !std::io::stdout().is_terminal() || crate::bg_rv::background_session() {
        return;
    }
    let windows = cfg!(windows);
    let launch = match crate::env_registry::env_str("CLAUDE_CODE_RESUME_HINT_COMMAND").filter(|launcher| valid_program(launcher, windows)) {
        Some(program) => Launch { program, flags: "" },
        None => Launch {
            program: program_for(crate::argv::args_os().next().as_deref().and_then(std::ffi::OsStr::to_str), windows, || std::env::current_exe().ok()),
            flags: crate::tui::resume_hint::launch_flags(),
        },
    };
    *lock(&STATE) = State { launch: Some(launch), ..State::new() };
    ARMED.store(true, Ordering::Relaxed);
}

fn with_reporter(act: impl FnOnce(&mut State, &Stamp<'_>) -> String) {
    if !armed() {
        return;
    }
    let token = lock(&TOKEN);
    let Some(stamp) = token.as_deref().and_then(Stamp::now) else {
        return;
    };
    let mut state = lock(&STATE);
    let bytes = act(&mut *state, &stamp);
    if !bytes.is_empty() {
        let mut out = std::io::stdout();
        let _ = out.write_all(bytes.as_bytes());
        let _ = out.flush();
    }
}

pub fn sync(source: Source<'_>, on_disk: impl FnOnce() -> bool) {
    with_reporter(|state, stamp| {
        if state.seen.as_ref().is_some_and(|seen| seen.covers(&source)) {
            return String::new();
        }
        let on_disk = source.session_id.is_some() && on_disk();
        state.seen = Some(Seen {
            session_id: source.session_id.map(str::to_string),
            prompted: source.prompted,
            cwd: source.cwd.to_path_buf(),
            on_disk,
            at: Instant::now(),
        });
        let command = match (&state.launch, source.cwd.to_str()) {
            (Some(launch), Some(cwd)) if !crate::code_mode::active() => {
                Some((build_resume_argv(&launch.program, launch.flags, source.session_id.filter(|_| on_disk)), cwd.to_string()))
            }
            _ => None,
        };
        state.reporter.report(stamp, command)
    });
}

pub fn resend() {
    with_reporter(|state, stamp| state.reporter.resend(stamp));
}

pub fn clear_on_user_exit() {
    with_reporter(|state, stamp| state.reporter.clear_on_user_exit(stamp));
    ARMED.store(false, Ordering::Relaxed);
}

pub fn dispose_without_clear() {
    ARMED.store(false, Ordering::Relaxed);
    lock(&STATE).reporter.dispose_without_clear();
}

pub fn relaunch_env() -> Option<(&'static str, String)> {
    lock(&TOKEN).clone().map(|token| (TOKEN_ENV, token))
}

#[cfg(test)]
pub(crate) fn reset_for_tests() {
    *lock(&TOKEN) = None;
    ARMED.store(false, Ordering::Relaxed);
    *lock(&STATE) = State::new();
}

#[cfg(test)]
mod tests {
    use super::*;

    const TOKEN: &str = "dummy-token-replace-me";
    const TIME: u64 = 1795543200;

    fn stamp(time: u64) -> Stamp<'static> {
        Stamp { token: TOKEN, pid: 74877, time }
    }

    fn dir(name: &str) -> String {
        if cfg!(windows) { format!(r"C:\{name}") } else { format!("/{name}") }
    }

    fn command(argv: &[&str], folder: &str) -> Option<Command> {
        Some((argv.iter().map(|arg| arg.to_string()).collect(), dir(folder)))
    }

    #[test]
    fn the_specification_examples_are_reproduced_byte_for_byte() {
        let nvim = format_report(TOKEN, 74877, TIME, &["nvim", "-S", "/home/user/.local/state/nvim/sessions/8f2c1d.vim"], None);
        assert_eq!(
            nvim.as_deref(),
            Some("\x1b]7577;pid=74877:time=1795543200:argv=bnZpbQ==,LVM=,L2hvbWUvdXNlci8ubG9jYWwvc3RhdGUvbnZpbS9zZXNzaW9ucy84ZjJjMWQudmlt:mac=9dbb99bfb856749a87563839d7ce9062818d78cf25909db93f309e0cd3b1909b\x1b\\")
        );
        assert_eq!(
            format_clear(TOKEN, 74877, TIME).as_deref(),
            Some("\x1b]7577;pid=74877:time=1795543200:clear=1:mac=c30603369f98fef581a4098be889175b0c74f0641e49f8b25f4326cb38f97c93\x1b\\")
        );
        if !cfg!(windows) {
            assert_eq!(
                format_report(TOKEN, 74877, TIME, &["lazygit"], Some("/home/user/src/project")).as_deref(),
                Some("\x1b]7577;pid=74877:time=1795543200:argv=bGF6eWdpdA==:cwd=L2hvbWUvdXNlci9zcmMvcHJvamVjdA==:mac=35cb909805c380336efd3689a125acc774a9dec8422a1d21492ebec06ca758e1\x1b\\")
            );
        }
        assert_eq!(
            format_report(TOKEN, 90412, TIME, &["resume-wrap", "ssh", "devbox"], None).as_deref(),
            Some("\x1b]7577;pid=90412:time=1795543200:argv=cmVzdW1lLXdyYXA=,c3No,ZGV2Ym94:mac=e76149d0ba54a83570ffab0583867dacdfa23928ba9d18604f0badea88b62b65\x1b\\")
        );
    }

    #[test]
    fn a_token_is_22_to_64_characters_of_the_url_safe_alphabet() {
        assert!(!valid_token(&"a".repeat(21)));
        assert!(valid_token(&"a".repeat(22)));
        assert!(valid_token(&"Z9_-".repeat(16)));
        assert!(!valid_token(&"a".repeat(65)));
        assert!(valid_token(TOKEN));
        for bad in ['+', '/', '=', '.', ' ', ':', 'é'] {
            assert!(!valid_token(&format!("{}{bad}", "a".repeat(22))), "{bad:?}");
        }
        assert!(!valid_token(""));
    }

    #[test]
    fn capture_takes_the_token_out_of_the_environment_children_inherit() {
        const STAGE: &str = "CLAUDE_RUST_OSC7577_TEST_STAGE";
        const NAME: &str = "terminal_io::program_resume::tests::capture_takes_the_token_out_of_the_environment_children_inherit";
        let run = |stage: &str, token: Option<&str>| {
            let mut child = std::process::Command::new(std::env::current_exe().expect("test binary"));
            child.args(["--exact", NAME, "--test-threads=1", "--quiet"]).env(STAGE, stage);
            child.stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null());
            if let Some(token) = token {
                child.env(TOKEN_ENV, token);
            }
            child.status().expect("test binary runs").success()
        };
        match std::env::var(STAGE).as_deref() {
            Ok(stage @ ("valid" | "invalid")) => {
                reset_for_tests();
                capture_token();
                assert!(std::env::var_os(TOKEN_ENV).is_none());
                assert_eq!(relaunch_env().is_some(), stage == "valid");
                assert!(run("grandchild", None));
            }
            Ok("grandchild") => assert!(std::env::var_os(TOKEN_ENV).is_none()),
            Ok(other) => panic!("unknown stage {other}"),
            Err(_) => {
                assert!(run("valid", Some("abcdefghijklmnopqrstuv_-0123456789")));
                assert!(run("invalid", Some("too-short")));
            }
        }
    }

    #[test]
    fn commands_the_protocol_cannot_carry_are_not_reported() {
        let report = |argv: &[&str], cwd: Option<&str>| format_report(TOKEN, 1, TIME, argv, cwd);
        let root = dir("work");
        let root = root.as_str();
        assert!(report(&["claude"], Some(root)).is_some());
        for program in ["./run.sh", "bin/claude", "-claude", ".", "..", "", "C:claude"] {
            assert!(report(&[program], Some(root)).is_none(), "{program:?}");
        }
        assert!(report(&[], Some(root)).is_none());
        assert!(report(&["claude", "", "x"], Some(root)).unwrap().contains(":argv=Y2xhdWRl,,eA==:"));
        assert!(report(&["claude"], Some("project")).is_none());
        for control in ['\u{0}', '\n', '\u{1f}', '\u{7f}', '\u{80}', '\u{9f}'] {
            let text = format!("a{control}b");
            assert!(report(&["claude", text.as_str()], Some(root)).is_none(), "{control:?}");
            assert!(report(&[format!("claude{control}").as_str()], Some(root)).is_none(), "{control:?}");
            assert!(report(&["claude"], Some(format!("{root}{control}").as_str())).is_none(), "{control:?}");
        }
        assert!(report(&["claude", "caf\u{e9} \u{202e}"], Some(root)).is_some());
        let many: Vec<String> = std::iter::once("claude".to_string()).chain((1..64).map(|n| n.to_string())).collect();
        assert!(format_report(TOKEN, 1, TIME, &many, None).is_some());
        let more: Vec<String> = many.iter().cloned().chain(["64".to_string()]).collect();
        assert!(format_report(TOKEN, 1, TIME, &more, None).is_none());
        let edge = MAX_SEQUENCE_BYTES - INTRODUCER.len() - MAC_BYTES - TERMINATOR.len();
        assert_eq!(sign(&"p".repeat(edge), TOKEN).map(|sequence| sequence.len()), Some(MAX_SEQUENCE_BYTES));
        assert!(sign(&"p".repeat(edge + 1), TOKEN).is_none());
        let fits = |length: usize| format_report(TOKEN, 1, TIME, &["claude", "x".repeat(length).as_str()], None);
        let longest = (1..MAX_SEQUENCE_BYTES).rev().find(|length| fits(*length).is_some()).unwrap();
        assert!(fits(longest).unwrap().len() > MAX_SEQUENCE_BYTES - 4);
        assert!(fits(longest + 1).is_none());
        assert!(format_report(TOKEN, 0, TIME, &["claude"], None).is_none());
        assert!(format_report(TOKEN, 1, 0, &["claude"], None).is_none());
        assert!(format_clear(TOKEN, 0, TIME).is_none());
    }

    #[test]
    fn windows_paths_are_absolute_with_a_drive_and_separator_or_a_share() {
        for absolute in [r"C:\Users\me\code", "C:/Users/me/code", r"\\server\share\code", r"z:\"] {
            assert!(is_absolute(absolute, true), "{absolute}");
        }
        for relative in [r"\code", "/code", "C:code", "/C:/Users/me/code", "code", r"\\", "1:/x"] {
            assert!(!is_absolute(relative, true), "{relative}");
        }
        assert!(is_absolute("/home/user", false));
        assert!(!is_absolute(r"C:\Users", false));
        assert!(valid_program(r"C:\Program Files\claude.exe", true));
        assert!(valid_program("claude.exe", true));
        assert!(!valid_program(r"bin\claude.exe", true));
        assert!(!valid_program("/C:/claude.exe", true));
    }

    #[test]
    fn the_reporter_writes_a_command_once_and_again_when_it_changes_or_is_resent() {
        let mut reporter = Reporter::new();
        let first = command(&["claude", "--resume", "a"], "work");
        let written = reporter.report(&stamp(TIME), first.clone());
        assert!(written.starts_with("\x1b]7577;pid=74877:time=1795543200:argv="));
        assert_eq!(reporter.report(&stamp(TIME + 5), first.clone()), "");
        let moved = command(&["claude", "--resume", "a"], "elsewhere");
        let (argv, cwd) = moved.clone().unwrap();
        assert_eq!(reporter.report(&stamp(TIME + 6), moved.clone()), format_report(TOKEN, 74877, TIME + 6, &argv, Some(cwd.as_str())).unwrap());
        let again = reporter.resend(&stamp(TIME + 60));
        assert_eq!(again, format_report(TOKEN, 74877, TIME + 60, &argv, Some(cwd.as_str())).unwrap());
        assert_eq!(reporter.report(&stamp(TIME + 61), moved), "");
    }

    #[test]
    fn a_command_that_cannot_be_reported_clears_the_record_first() {
        let mut reporter = Reporter::new();
        assert_eq!(reporter.report(&stamp(TIME), None), "");
        assert_eq!(reporter.resend(&stamp(TIME)), "");
        assert!(!reporter.report(&stamp(TIME), command(&["claude"], "work")).is_empty());
        let long = "x".repeat(MAX_SEQUENCE_BYTES);
        let cleared = reporter.report(&stamp(TIME + 1), command(&["claude", long.as_str()], "work"));
        assert_eq!(cleared, format_clear(TOKEN, 74877, TIME + 1).unwrap());
        assert_eq!(reporter.report(&stamp(TIME + 2), None), "");
        assert_eq!(reporter.resend(&stamp(TIME + 3)), "");
        assert!(!reporter.report(&stamp(TIME + 4), command(&["claude"], "work")).is_empty());
        assert_eq!(reporter.report(&stamp(TIME + 5), None), format_clear(TOKEN, 74877, TIME + 5).unwrap());
    }

    #[test]
    fn only_a_quit_the_user_asked_for_clears_the_record() {
        let mut quit = Reporter::new();
        quit.report(&stamp(TIME), command(&["claude"], "work"));
        assert_eq!(quit.clear_on_user_exit(&stamp(TIME + 1)), format_clear(TOKEN, 74877, TIME + 1).unwrap());
        assert_eq!(quit.clear_on_user_exit(&stamp(TIME + 2)), "");
        assert_eq!(quit.report(&stamp(TIME + 2), command(&["claude", "x"], "work")), "");

        let mut hung_up = Reporter::new();
        hung_up.report(&stamp(TIME), command(&["claude"], "work"));
        hung_up.dispose_without_clear();
        assert_eq!(hung_up.clear_on_user_exit(&stamp(TIME + 1)), "");
        assert_eq!(hung_up.resend(&stamp(TIME + 1)), "");
        assert_eq!(hung_up.report(&stamp(TIME + 1), command(&["claude", "x"], "work")), "");
    }

    fn launch_flags(args: &[&str]) -> String {
        use clap::CommandFactory;
        let mut command = crate::Cli::command();
        command.build();
        crate::tui::resume_hint::repeatable(&command, &args.iter().map(|arg| arg.to_string()).collect::<Vec<_>>())
    }

    #[test]
    fn the_resume_command_repeats_safe_launch_flags_and_names_the_session() {
        let flags = launch_flags(&[
            "--model", "haiku", "--permission-mode", "plan", "--effort", "high", "--add-dir", "/tmp/x",
            "--resume", "old", "-c", "--session-id", "0d2a7c4e-0000-4000-8000-000000000000", "--fork-session", "fix the bug",
        ]);
        assert_eq!(
            build_resume_argv("claude", &flags, Some("new-id")),
            ["claude", "--model", "haiku", "--permission-mode", "plan", "--effort", "high", "--add-dir", "/tmp/x", "--resume", "new-id"]
        );
        assert_eq!(build_resume_argv("claude", &flags, None)[..3], ["claude", "--model", "haiku"]);
        assert!(!build_resume_argv("claude", &flags, None).contains(&"--resume".to_string()));
        assert_eq!(build_resume_argv("claude", &launch_flags(&["-p", "hi", "--model", "haiku"]), None), ["claude", "--model", "haiku"]);
        let token = format!("ghp_{}", "a".repeat(36));
        for secret in [vec!["--model", "haiku", "--debug", token.as_str()], vec!["--model", "haiku", "--plugin-url", "https://me:hunter2@example.com/p"]] {
            assert_eq!(build_resume_argv("claude", &launch_flags(&secret), Some("id")), ["claude", "--resume", "id"], "{secret:?}");
        }
        assert_eq!(build_resume_argv("claude", &launch_flags(&["--model", "haiku", "--append-system-prompt", "be brief"]), Some("id")), ["claude", "--resume", "id"]);
        let root = if cfg!(windows) { r"C:\work" } else { "/work" };
        assert!(format_report(TOKEN, 1, TIME, &build_resume_argv("claude", &flags, Some("new-id")), Some(root)).is_some());
    }

    #[test]
    fn a_session_started_as_mikmik_resumes_as_mikmik() {
        assert_eq!(program_for(Some("mikmik"), false, || None), "mikmik");
        assert_eq!(program_for(Some("mikmik"), true, || None), "mikmik");
        assert_eq!(program_for(Some("mikmik; rm -rf x"), false, || None), "claude");
    }

    #[test]
    fn the_program_is_an_absolute_start_path_this_executable_or_claude() {
        let exe = || Some(PathBuf::from("/opt/claude/bin/claude"));
        assert_eq!(program_for(Some("/usr/local/bin/claude"), false, || None), "/usr/local/bin/claude");
        assert_eq!(program_for(Some("claude"), false, || panic!("not read")), "claude");
        assert_eq!(program_for(Some("./target/release/claude"), false, exe), "/opt/claude/bin/claude");
        assert_eq!(program_for(Some("./claude"), false, || None), "claude");
        assert_eq!(program_for(None, false, || None), "claude");
        assert_eq!(program_for(Some(r"C:\tools\claude.exe"), true, || None), r"C:\tools\claude.exe");
        assert_eq!(program_for(Some(r".\claude.exe"), true, || Some(PathBuf::from(r"C:\tools\claude.exe"))), r"C:\tools\claude.exe");
    }
}
