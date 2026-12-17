mod apple;
mod editor;
mod interrupted;

pub(crate) use editor::{wheel_sensitivity, WheelSensitivity};

use ratatui::style::Color;
use serde_json::Value;
use std::cell::Cell;
use std::io::{IsTerminal, Read};
use std::process::Stdio;
use std::time::{Duration, Instant};

pub(crate) fn restore_interrupted_at_start() {
    let in_iterm2 = crate::runtime_env::var("TERM_PROGRAM").is_ok_and(|program| program == "iTerm.app");
    let color = crate::daemon_client::claude_color_level(std::io::stdout().is_terminal()) > 0;
    for restored in apple::restore_interrupted(in_iterm2) {
        let Some(notice) = interrupted::notice(restored.app, restored.domain, &restored.outcome, color) else { continue };
        match notice.stream {
            interrupted::Stream::Stdout => println!("{}", notice.text),
            interrupted::Stream::Stderr => eprintln!("{}", notice.text),
        }
    }
}

const NATIVE: &[(&str, &str)] = &[
    ("ghostty", "Ghostty"),
    ("kitty", "Kitty"),
    ("iTerm.app", "iTerm2"),
    ("WezTerm", "WezTerm"),
    ("WarpTerminal", "Warp"),
    ("windows-terminal", "Windows Terminal"),
];

const NATIVE_ROW: &[(&str, &str)] = &[
    ("ghostty", "Ghostty"),
    ("kitty", "Kitty"),
    ("WarpTerminal", "Warp"),
    ("WezTerm", "WezTerm"),
    ("windows-terminal", "Windows Terminal 1.25 or later"),
];

const EDITOR_FAMILIES: &[&str] = &["vscode", "cursor", "windsurf", "alacritty", "zed"];

const ITERM_BUNDLE: &str = "com.googlecode.iterm2";

const ITERM_CLIPBOARD_STEPS: &str =
    "iTerm2 \u{2192} Settings \u{2192} General \u{2192} Selection \u{2192} check \"Applications in terminal may access clipboard\"";

const DEFAULTS: &str = "/usr/bin/defaults";

const TOOL_TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Palette {
    success: Color,
    warning: Color,
}

impl Palette {
    pub(crate) fn new(success: Color, warning: Color) -> Palette {
        Palette { success, warning }
    }
}

thread_local! {
    static PALETTE: Cell<Option<Palette>> = const { Cell::new(None) };
}

pub(super) fn success(text: &str) -> String {
    let open = PALETTE.with(Cell::get).and_then(|palette| foreground(palette.success));
    paint(text, open.as_deref(), "\x1b[39m")
}

pub(super) fn warning(text: &str) -> String {
    let open = PALETTE.with(Cell::get).and_then(|palette| foreground(palette.warning));
    paint(text, open.as_deref(), "\x1b[39m")
}

pub(crate) fn paint_error(color: Color, text: &str) -> String {
    paint(text, foreground(color).as_deref(), "\x1b[39m")
}

pub(super) fn dim(text: &str) -> String {
    paint(text, Some("\x1b[2m"), "\x1b[22m")
}

fn paint(text: &str, open: Option<&str>, close: &str) -> String {
    let Some(open) = open else { return text.to_string() };
    text.split('\n').map(|line| format!("{open}{line}{close}")).collect::<Vec<_>>().join("\n")
}

fn foreground(color: Color) -> Option<String> {
    let code = match color {
        Color::Rgb(r, g, b) => return Some(format!("\x1b[38;2;{r};{g};{b}m")),
        Color::Indexed(index) => return Some(format!("\x1b[38;5;{index}m")),
        Color::Reset => return None,
        Color::Black => 30,
        Color::Red => 31,
        Color::Green => 32,
        Color::Yellow => 33,
        Color::Blue => 34,
        Color::Magenta => 35,
        Color::Cyan => 36,
        Color::Gray => 37,
        Color::DarkGray => 90,
        Color::LightRed => 91,
        Color::LightGreen => 92,
        Color::LightYellow => 93,
        Color::LightBlue => 94,
        Color::LightMagenta => 95,
        Color::LightCyan => 96,
        Color::White => 97,
    };
    Some(format!("\x1b[{code}m"))
}

fn env(name: &str) -> Option<String> {
    crate::config::launch_env(name)
}

fn detected_terminal() -> Option<String> {
    crate::tips::terminal()
}

pub(crate) fn meta_setting_terminal() -> Option<&'static str> {
    let terminal = detected_terminal();
    lookup(NATIVE, terminal.as_deref())
        .or_else(|| (terminal.as_deref() == Some("Apple_Terminal") && apple::macos_major().unwrap_or(0) >= 27).then_some("Terminal"))
}

pub(crate) struct Offer {
    pub apple: bool,
    pub recommended: String,
    pub bullets: Vec<&'static str>,
    pub option_meta: bool,
}

pub(crate) const OPTION_META_COST: &str = "With it on, the Option key no longer types characters such as \u{e9}, or on some keyboard layouts @, |, [, ], {, } and backslash. To undo it, uncheck \"Use Option as Meta key\" in Terminal \u{2192} Settings \u{2192} Profiles \u{2192} Keyboard, for your default and startup profiles.";

pub(crate) fn onboarding_offer() -> Option<Offer> {
    let terminal = detected_terminal();
    let terminal = terminal.as_deref();
    let apple = terminal == Some("Apple_Terminal");
    let supported = (apple && cfg!(target_os = "macos")) || matches!(terminal, Some("vscode" | "cursor" | "windsurf" | "alacritty" | "zed"));
    if !supported || remote_editor() {
        return None;
    }
    let option_meta = apple && apple::macos_major().unwrap_or(0) < 27;
    let mut parts = Vec::new();
    if option_meta {
        parts.push("Option+Enter for newlines");
    }
    if !screen_reader() {
        parts.push("no audible bell");
    }
    let recommended = parts.join(" and ");
    if apple && recommended.is_empty() {
        return None;
    }
    let bullets = if matches!(terminal, Some("vscode" | "cursor" | "windsurf")) {
        vec!["Shift+Enter for newlines", "Faster scrolling", "GPU acceleration off to prevent garbled text"]
    } else {
        vec!["Shift+Enter for newlines"]
    };
    Some(Offer { apple, recommended, bullets, option_meta })
}

fn remote_editor() -> bool {
    remote_editor_in(&env("VSCODE_GIT_ASKPASS_MAIN").unwrap_or_default(), &env("PATH").unwrap_or_default())
}

fn remote_editor_in(askpass: &str, path: &str) -> bool {
    let servers = [".vscode-server", ".cursor-server", ".windsurf-server", ".devin-server"];
    servers.iter().any(|server| askpass.contains(server) || path.contains(server))
}

pub(crate) fn description() -> String {
    let terminal = detected_terminal();
    let terminal = terminal.as_deref();
    if terminal == Some("Apple_Terminal") {
        return if apple::macos_major().unwrap_or(0) < 27 {
            "Turn on \"Use Option as Meta key\" for Option+Enter newlines and turn off the audible bell (stays on in screen-reader mode)"
        } else {
            "Turn off the audible bell (it stays on in screen-reader mode)"
        }.to_string();
    }
    if let Some(name) = lookup(NATIVE_ROW, terminal) {
        return format!("Check terminal setup (Shift+Enter already works in {name})");
    }
    if env("__CFBundleIdentifier").as_deref() == Some(ITERM_BUNDLE) && iterm_host(terminal) {
        return "Turn on iTerm2 clipboard access for /copy".to_string();
    }
    if matches!(terminal, Some("vscode" | "cursor" | "windsurf")) {
        return "Set up Shift+Enter for newlines and faster scrolling, and turn off GPU acceleration to prevent garbled text".to_string();
    }
    "Set up Shift+Enter for newlines".to_string()
}

fn lookup(table: &[(&str, &'static str)], terminal: Option<&str>) -> Option<&'static str> {
    let terminal = terminal?;
    table.iter().find(|(key, _)| *key == terminal).map(|(_, name)| *name)
}

fn iterm_host(terminal: Option<&str>) -> bool {
    matches!(terminal, Some("iTerm.app" | "tmux" | "screen") | None)
}

pub(crate) fn run(palette: Palette) -> Result<String, String> {
    struct Finished;
    impl Drop for Finished {
        fn drop(&mut self) {
            PALETTE.with(|cell| cell.set(None));
        }
    }
    PALETTE.with(|cell| cell.set(Some(palette)));
    let _finished = Finished;
    std::panic::catch_unwind(dispatch).unwrap_or_else(|payload| {
        let detail = payload
            .downcast_ref::<&str>()
            .map(|text| text.to_string())
            .or_else(|| payload.downcast_ref::<String>().cloned())
            .unwrap_or_else(|| "unknown panic".to_string());
        Err(format!("Terminal setup failed unexpectedly: {detail}"))
    })
}

pub(crate) fn panic_is_caught_here() -> bool {
    cfg!(panic = "unwind") && PALETTE.with(Cell::get).is_some()
}

fn dispatch() -> Result<String, String> {
    let terminal = detected_terminal();
    let terminal = terminal.as_deref();
    let macos = cfg!(target_os = "macos");
    if macos && env("__CFBundleIdentifier").as_deref() == Some(ITERM_BUNDLE) && iterm_host(terminal) {
        return Ok(format!("{}{}", iterm_clipboard(), native_text("iTerm2")));
    }
    if let Some(name) = lookup(NATIVE, terminal) {
        return Ok(native_text(name));
    }
    match terminal {
        Some("Apple_Terminal") if macos => apple::run(screen_reader()),
        Some(family) if EDITOR_FAMILIES.contains(&family) => editor::run(family),
        _ => Ok(unsupported_text(terminal, macos)),
    }
}

fn tmux_hint() -> Option<String> {
    if env("TERM_PROGRAM").as_deref() != Some("tmux") {
        return None;
    }
    let bold = |text: &str| format!("\x1b[1m{text}\x1b[22m");
    Some(format!(
        "Inside tmux, Shift+Enter also needs these lines in ~/.tmux.conf:\n  {}\n  {}\nThen run {}, detach and reattach, and restart Claude Code.",
        bold("set -s extended-keys on"),
        bold("set -as terminal-features 'xterm*:extkeys'"),
        bold("tmux source-file ~/.tmux.conf"),
    ))
}

pub(crate) fn report_has_tmux_hint() -> bool {
    tmux_hint().is_some()
}

fn native_text(name: &str) -> String {
    let detail = tmux_hint().unwrap_or_else(|| "No configuration needed. Just use Shift+Enter to add newlines.".to_string());
    format!("Shift+Enter is natively supported in {name}.\n\n{detail}")
}

fn unsupported_text(terminal: Option<&str>, macos: bool) -> String {
    let name = terminal.filter(|name| !name.is_empty()).unwrap_or("your current terminal");
    let apple = if macos { "   \u{2022} macOS: Apple Terminal\n" } else { "" };
    let remote_iterm = if env("LC_TERMINAL").as_deref() == Some("iTerm2") {
        format!(
            "\n\nYou seem to be connected from iTerm2 on another computer. For /copy to reach your clipboard there, on that computer open:\n{}",
            dim(ITERM_CLIPBOARD_STEPS)
        )
    } else {
        String::new()
    };
    let tmux = tmux_hint().map(|hint| format!("\n\n{hint}")).unwrap_or_default();
    format!(
        "Terminal setup can't run from {name}.\n\nThis command sets up Shift+Enter for multi-line prompts.\n{}\n\nTo set up the shortcut (optional):\n1. Exit tmux/screen temporarily\n2. Run /terminal-setup directly in one of these terminals:\n{apple}   \u{2022} IDE: VSCode, Cursor, Devin Desktop, Zed\n   \u{2022} Other: Alacritty\n3. Return to tmux/screen - settings will persist\n\n{}{tmux}{remote_iterm}",
        dim("You can already use backslash (\\\\) + return to add newlines."),
        dim("iTerm2, WezTerm, Ghostty, Kitty, Warp, and Windows Terminal support Shift+Enter natively."),
    )
}

fn iterm_clipboard() -> String {
    let failed = || format!("{}\n{}\n\n", warning("Couldn't update iTerm2 clipboard setting."), dim(ITERM_CLIPBOARD_STEPS));
    match tool(DEFAULTS, &["read", ITERM_BUNDLE, "AllowClipboardAccess"]) {
        Ok((0, stdout)) if stdout.trim() == "1" => {
            return format!("{}\n\n", success("iTerm2 clipboard access already enabled"));
        }
        Ok(_) => {}
        Err(_) => return failed(),
    }
    match tool(DEFAULTS, &["write", ITERM_BUNDLE, "AllowClipboardAccess", "-bool", "true"]) {
        Ok((0, _)) => format!(
            "{}\n{}\n\n",
            success("Enabled \"Applications in terminal may access clipboard\" in iTerm2"),
            dim("Restart iTerm2 for this to take effect. Undo: defaults write com.googlecode.iterm2 AllowClipboardAccess -bool false"),
        ),
        _ => failed(),
    }
}

fn tool(program: &str, args: &[&str]) -> std::io::Result<(i32, String)> {
    let mut command = crate::platform::command(program);
    command.args(args).env_clear();
    for name in ["HOME", "USER"] {
        if let Some(value) = crate::config::launch_env_os(name) {
            command.env(name, value);
        }
    }
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let mut stdout = child.stdout.take().expect("piped stdout");
    let reader = std::thread::spawn(move || {
        let mut out = Vec::new();
        let _ = stdout.read_to_end(&mut out);
        out
    });
    let deadline = Instant::now() + TOOL_TIMEOUT;
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(std::io::Error::new(std::io::ErrorKind::TimedOut, format!("{program} did not finish")));
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let out = reader.join().unwrap_or_default();
    Ok((status.code().unwrap_or(-1), String::from_utf8_lossy(&out).into_owned()))
}

const TRUSTED_SOURCES: [&str; 3] = ["policySettings", "flagSettings", "userSettings"];

static SCREEN_READER: std::sync::OnceLock<Option<&'static str>> = std::sync::OnceLock::new();

pub(crate) fn settle_screen_reader(flag: bool) {
    let sources = crate::config::settings_sources();
    let gate = crate::config::growthbook_feature("tengu_ax_screen_reader");
    let source = reader_source(flag, env("CLAUDE_AX_SCREEN_READER"), &sources, gate);
    if SCREEN_READER.set(source).is_ok() {
        crate::terminal_io::screen_reader::prepare_startup(source, flag, &sources);
    }
}

pub(crate) fn screen_reader() -> bool {
    match SCREEN_READER.get() {
        Some(source) => source.is_some(),
        None => reader_source(crate::argv::args().any(|arg| arg == "--ax-screen-reader"), env("CLAUDE_AX_SCREEN_READER"), &[], None).is_some(),
    }
}

pub(crate) fn screen_reader_on() -> bool {
    SCREEN_READER.get().is_some_and(Option::is_some)
}

fn reader_source(flag: bool, launch: Option<String>, sources: &[(String, Value)], gate: Option<Value>) -> Option<&'static str> {
    if gate == Some(Value::Bool(false)) {
        return None;
    }
    let trusted = || {
        TRUSTED_SOURCES
            .iter()
            .filter_map(|name| sources.iter().find(|(source, _)| source.as_str() == *name).map(|(_, settings)| settings))
    };
    if flag {
        Some("flag")
    } else if let Some(on) = crate::env_registry::parse_tri(launch.as_deref().or_else(|| {
        trusted().find_map(|settings| settings.get("env")?.get("CLAUDE_AX_SCREEN_READER")?.as_str())
    })) {
        on.then_some("env")
    } else {
        (trusted().find_map(|settings| settings.get("axScreenReader")).and_then(Value::as_bool) == Some(true)).then_some("settings")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paints_each_line_like_chalk() {
        PALETTE.with(|cell| cell.set(Some(Palette::new(Color::Rgb(78, 186, 101), Color::Indexed(220)))));
        assert_eq!(success("Configured"), "\x1b[38;2;78;186;101mConfigured\x1b[39m");
        assert_eq!(warning("a\nb"), "\x1b[38;5;220ma\x1b[39m\n\x1b[38;5;220mb\x1b[39m");
        assert_eq!(dim("x\n"), "\x1b[2mx\x1b[22m\n\x1b[2m\x1b[22m");
        PALETTE.with(|cell| cell.set(None));
        assert_eq!(success("plain"), "plain");
    }

    #[test]
    fn a_remote_editor_session_is_told_by_its_server_directory() {
        assert!(remote_editor_in("/home/me/.vscode-server/bin/abc/extensions/git/dist/askpass-main.js", ""));
        assert!(remote_editor_in("", "/usr/bin:/home/me/.cursor-server/bin/remote-cli"));
        assert!(remote_editor_in("", "/home/me/.windsurf-server/bin/x:/usr/bin"));
        assert!(remote_editor_in("", "/home/me/.devin-server/bin/remote-cli"));
        assert!(!remote_editor_in("/Applications/Visual Studio Code.app/Contents/Resources/app/extensions/git/dist/askpass-main.js", "/usr/local/bin:/usr/bin"));
    }

    #[test]
    fn native_report_matches_the_reference() {
        assert_eq!(
            native_text("Warp"),
            "Shift+Enter is natively supported in Warp.\n\nNo configuration needed. Just use Shift+Enter to add newlines."
        );
        assert_eq!(lookup(NATIVE, Some("iTerm.app")), Some("iTerm2"));
        assert_eq!(lookup(NATIVE_ROW, Some("iTerm.app")), None);
    }

    #[test]
    fn unsupported_text_names_the_terminal() {
        let text = unsupported_text(Some("tmux"), true);
        assert!(text.starts_with("Terminal setup can't run from tmux.\n\n"));
        assert!(text.contains("   \u{2022} macOS: Apple Terminal\n   \u{2022} IDE: VSCode, Cursor, Devin Desktop, Zed\n"));
        assert!(text.contains("backslash (\\\\) + return"));
        assert!(unsupported_text(None, false).starts_with("Terminal setup can't run from your current terminal."));
    }

    #[test]
    fn screen_reader_ignores_repository_settings() {
        use serde_json::json;
        let sources = |list: &[(&str, Value)]| list.iter().map(|(name, value)| (name.to_string(), value.clone())).collect::<Vec<_>>();
        let user_on = sources(&[("userSettings", json!({"axScreenReader": true})), ("projectSettings", json!({"axScreenReader": false})), ("localSettings", json!({"env": {"CLAUDE_AX_SCREEN_READER": ""}}))]);
        assert_eq!(reader_source(false, None, &user_on, None), Some("settings"));
        let project_on = sources(&[("projectSettings", json!({"axScreenReader": true, "env": {"CLAUDE_AX_SCREEN_READER": "1"}}))]);
        assert_eq!(reader_source(false, None, &project_on, None), None);
        let flag_off = sources(&[("userSettings", json!({"axScreenReader": true})), ("flagSettings", json!({"axScreenReader": false}))]);
        assert_eq!(reader_source(false, None, &flag_off, None), None);
        let policy_on = sources(&[("flagSettings", json!({"axScreenReader": false})), ("policySettings", json!({"axScreenReader": true}))]);
        assert_eq!(reader_source(false, None, &policy_on, None), Some("settings"));
        assert_eq!(reader_source(false, Some(String::new()), &user_on, None), Some("settings"));
        assert_eq!(reader_source(false, Some("invalid".into()), &user_on, None), Some("settings"));
        assert_eq!(reader_source(false, Some("1".into()), &[], None), Some("env"));
        assert_eq!(reader_source(false, Some("off".into()), &user_on, None), None);
        assert_eq!(reader_source(false, Some("0".into()), &[], None), None);
        assert_eq!(reader_source(false, Some("yes".into()), &[], None), Some("env"));
        assert_eq!(reader_source(true, Some(String::new()), &project_on, None), Some("flag"));
        assert_eq!(reader_source(true, None, &[], Some(Value::Bool(false))), None);
    }

    #[test]
    fn remote_and_wsl_sessions_are_named_before_term() {
        let detect = |vars: &[(&str, &str)]| {
            let vars: Vec<(String, String)> = vars.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
            crate::tips::terminal_in(move |name| vars.iter().find(|(k, _)| k == name).map(|(_, v)| v.clone()), true)
        };
        assert_eq!(detect(&[("TERM", "alacritty"), ("SSH_CONNECTION", "1 2 3 4")]).as_deref(), Some("ssh-session"));
        assert_eq!(detect(&[("TERM", "alacritty"), ("WSL_DISTRO_NAME", "Ubuntu")]).as_deref(), Some("wsl-Ubuntu"));
        assert_eq!(detect(&[("TERM", "alacritty"), ("MSYSTEM", "MINGW64")]).as_deref(), Some("mingw64"));
        assert_eq!(detect(&[("TERM", "alacritty")]).as_deref(), Some("alacritty"));
        assert_eq!(detect(&[("TERM_PROGRAM", ""), ("TMUX", "/tmp/tmux")]).as_deref(), Some("tmux"));
        assert_eq!(detect(&[("TERM_PROGRAM", "Apple_Terminal"), ("SSH_TTY", "/dev/ttys1")]).as_deref(), Some("Apple_Terminal"));
        assert_eq!(crate::tips::terminal_in(|_| None, false).as_deref(), Some("non-interactive"));
    }
}
