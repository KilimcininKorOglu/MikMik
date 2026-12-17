use std::path::{Path, PathBuf};
use std::process::Stdio;

pub const SCHEME: &str = "claude-cli";
const HANDLER_NAME: &str = "Claude Code URL Handler";
const DESKTOP_FILE: &str = "claude-code-url-handler.desktop";

pub fn desktop_entry_path() -> PathBuf {
    let data = super::env("XDG_DATA_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| crate::platform::home_dir().unwrap_or_default().join(".local").join("share"));
    data.join("applications").join(DESKTOP_FILE)
}

pub fn desktop_exec_line(exe: &str) -> String {
    format!("Exec=\"{exe}\" --handle-uri %u")
}

pub fn desktop_entry(exe: &str) -> String {
    format!(
        "[Desktop Entry]\nName={HANDLER_NAME}\nComment=Handle {SCHEME}:// deep links for Claude Code\n{}\nType=Application\nNoDisplay=true\nMimeType=x-scheme-handler/{SCHEME};\n",
        desktop_exec_line(exe)
    )
}

#[derive(Debug)]
pub struct RegisterError {
    pub message: String,
    pub code: &'static str,
    pub errno: Option<i32>,
}

impl std::fmt::Display for RegisterError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

fn io_error(error: std::io::Error) -> RegisterError {
    RegisterError { message: error.to_string(), code: "EIO", errno: crate::platform::errno(&error) }
}

pub fn register_linux(exe: &str) -> Result<(), RegisterError> {
    let path = desktop_entry_path();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(io_error)?;
    }
    std::fs::write(&path, desktop_entry(exe)).map_err(io_error)?;
    if let Some(xdg_mime) = super::which("xdg-mime") {
        let code = crate::platform::command(xdg_mime)
            .args(["default", DESKTOP_FILE, &format!("x-scheme-handler/{SCHEME}")])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|status| status.code().unwrap_or(1))
            .unwrap_or(1);
        if code != 0 {
            return Err(RegisterError { message: format!("xdg-mime exited with code {code}"), code: "XDG_MIME_FAILED", errno: None });
        }
    }
    crate::skills::debug_log_line(&format!("Registered {SCHEME}:// protocol handler at {}", path.display()));
    Ok(())
}

pub fn linux_registered(exe: &str) -> bool {
    std::fs::read_to_string(desktop_entry_path()).is_ok_and(|text| text.contains(&desktop_exec_line(exe)))
}

fn registry_key() -> String {
    format!("HKEY_CURRENT_USER\\Software\\Classes\\{SCHEME}")
}

fn registry_command_key() -> String {
    format!("{}\\shell\\open\\command", registry_key())
}

pub fn windows_command(exe: &str) -> String {
    format!("\"{exe}\" --handle-uri \"%1\"")
}

pub fn windows_reg_adds(exe: &str) -> Vec<Vec<String>> {
    let key = registry_key();
    vec![
        vec!["add".into(), key.clone(), "/ve".into(), "/d".into(), format!("URL:{HANDLER_NAME}"), "/f".into()],
        vec!["add".into(), key, "/v".into(), "URL Protocol".into(), "/d".into(), String::new(), "/f".into()],
        vec!["add".into(), registry_command_key(), "/ve".into(), "/d".into(), windows_command(exe), "/f".into()],
    ]
}

pub fn register_windows(exe: &str) -> Result<(), RegisterError> {
    for args in windows_reg_adds(exe) {
        let code = crate::platform::command("reg")
            .args(&args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|status| status.code().unwrap_or(1))
            .unwrap_or(1);
        if code != 0 {
            return Err(RegisterError { message: format!("reg add exited with code {code}"), code: "REG_FAILED", errno: None });
        }
    }
    crate::skills::debug_log_line(&format!("Registered {SCHEME}:// protocol handler in Windows registry"));
    Ok(())
}

pub fn windows_registered(exe: &str) -> bool {
    let ran = super::run("reg", &["query", &registry_command_key(), "/ve"], None, std::time::Duration::from_secs(10));
    ran.code == 0 && ran.stdout.contains(&windows_command(exe))
}

const LINUX_TERMINALS: [&str; 10] =
    ["ghostty", "kitty", "alacritty", "wezterm", "gnome-terminal", "konsole", "xfce4-terminal", "mate-terminal", "tilix", "xterm"];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Terminal {
    pub name: String,
    pub command: String,
}

pub fn detect_linux() -> Option<Terminal> {
    if let Some(configured) = super::env("TERMINAL") {
        if let Some(command) = super::which(&configured) {
            let name = Path::new(&configured).file_name().map_or(configured.clone(), |name| name.to_string_lossy().into_owned());
            return Some(Terminal { name, command });
        }
    }
    if let Some(command) = super::which("x-terminal-emulator") {
        return Some(Terminal { name: "x-terminal-emulator".into(), command });
    }
    LINUX_TERMINALS
        .iter()
        .find_map(|name| super::which(name).map(|command| Terminal { name: name.to_string(), command }))
}

pub fn detect_windows() -> Terminal {
    for (program, name) in [("wt.exe", "Windows Terminal"), ("pwsh.exe", "PowerShell"), ("powershell.exe", "PowerShell")] {
        if let Some(command) = super::which(program) {
            return Terminal { name: name.into(), command };
        }
    }
    let command = super::env("ComSpec").unwrap_or_else(|| {
        let root = super::env("SystemRoot").unwrap_or_else(|| "C:\\Windows".to_string());
        format!("{root}\\System32\\cmd.exe")
    });
    Terminal { name: "Command Prompt".into(), command }
}

pub fn linux_args(terminal: &str, exe: &str, cwd: Option<&str>, plain: &[String], shell_safe: &[String]) -> (Vec<String>, Option<String>) {
    let mut args: Vec<String> = Vec::new();
    let mut with = |prefix: &[String], tail: &[String]| {
        args.extend_from_slice(prefix);
        args.push(exe.to_string());
        args.extend_from_slice(tail);
    };
    let owned = |items: &[&str]| items.iter().map(|item| item.to_string()).collect::<Vec<_>>();
    let mut start_in = None;
    match (terminal, cwd) {
        ("gnome-terminal", Some(cwd)) => with(&[format!("--working-directory={cwd}"), "--".into()], plain),
        ("gnome-terminal", None) => with(&owned(&["--"]), plain),
        ("konsole", Some(cwd)) => with(&owned(&["--workdir", cwd, "-e"]), plain),
        ("konsole", None) => with(&owned(&["-e"]), plain),
        ("kitty", Some(cwd)) => with(&owned(&["--directory", cwd]), plain),
        ("kitty", None) => with(&[], plain),
        ("wezterm", Some(cwd)) => with(&owned(&["start", "--cwd", cwd, "--"]), plain),
        ("wezterm", None) => with(&owned(&["start", "--"]), plain),
        ("alacritty", Some(cwd)) => with(&owned(&["--working-directory", cwd, "-e"]), plain),
        ("alacritty", None) => with(&owned(&["-e"]), plain),
        ("ghostty", Some(cwd)) => with(&[format!("--working-directory={cwd}"), "-e".into()], shell_safe),
        ("ghostty", None) => with(&owned(&["-e"]), shell_safe),
        ("xfce4-terminal" | "mate-terminal", Some(cwd)) => with(&[format!("--working-directory={cwd}"), "-x".into()], plain),
        ("xfce4-terminal" | "mate-terminal", None) => with(&owned(&["-x"]), plain),
        ("tilix", Some(cwd)) => with(&[format!("--working-directory={cwd}"), "-e".into()], shell_safe),
        ("tilix", None) => with(&owned(&["-e"]), shell_safe),
        (_, cwd) => {
            with(&owned(&["-e"]), shell_safe);
            start_in = cwd.map(str::to_string);
        }
    }
    (args, start_in)
}

pub fn powershell_quote(path: &str) -> Result<String, String> {
    if path.chars().any(|ch| ('\u{2018}'..='\u{201b}').contains(&ch)) {
        return Err("Cannot safely quote a Unicode single-quote variant (U+2018-U+201B) in a PowerShell path; install Windows Terminal (wt.exe).".into());
    }
    Ok(format!("'{}'", path.replace('"', "").replace('\'', "''")))
}

pub fn cmd_quote(arg: &str) -> String {
    let flattened: String = arg.chars().map(|ch| if ch == '\n' || ch == '\t' { ' ' } else { ch }).filter(|ch| *ch != '"' && *ch != '%').collect();
    let trailing = flattened.len() - flattened.trim_end_matches('\\').len();
    format!("\"{flattened}{}\"", "\\".repeat(trailing))
}

pub fn windows_args(terminal: &str, exe: &str, cwd: Option<&str>, shell_safe: &[String]) -> Result<(Vec<String>, bool), String> {
    match terminal {
        "Windows Terminal" => {
            let escape = |text: &str| text.replace(';', "\\;");
            let mut args = Vec::new();
            if let Some(cwd) = cwd {
                args.extend(["-d".to_string(), escape(cwd)]);
            }
            args.extend(["--".to_string(), escape(exe)]);
            args.extend_from_slice(shell_safe);
            Ok((args, false))
        }
        "PowerShell" => Ok((vec!["-NoExit".into(), "-Command".into(), format!("& {} {}", powershell_quote(exe)?, shell_safe.join(" "))], false)),
        _ => {
            let line = std::iter::once(cmd_quote(exe)).chain(shell_safe.iter().map(|arg| cmd_quote(arg))).collect::<Vec<_>>().join(" ");
            Ok((vec!["/d".into(), "/v:off".into(), "/s".into(), "/k".into(), format!("\"{line}\"")], true))
        }
    }
}

pub fn spawn_detached(command: &str, args: &[String], cwd: Option<&str>) -> bool {
    let attempt = |cwd: Option<&str>| {
        let mut builder = crate::platform::command(command);
        builder.args(args).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
        if let Some(cwd) = cwd {
            builder.current_dir(cwd);
        }
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            builder.process_group(0);
        }
        match builder.spawn() {
            Ok(_) => true,
            Err(error) => {
                crate::skills::debug_log_at("ERROR", &format!("Failed to spawn {command}: {error}"));
                false
            }
        }
    };
    attempt(cwd) || (cwd.is_some() && attempt(None))
}

pub const PLUGIN_GIT_REFUSAL: &str = "A link can't fill in /plugin install with a git address. Type it yourself.";

static PLUGIN_GIT: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
    regex::Regex::new(r"(?i)/(?:plugins?|marketplace)\s+i(?:nstall)?\s+(?:[^\s\-]\S*)?[/:]").expect("valid pattern")
});

pub fn refuses_plugin_git(query: &str) -> bool {
    PLUGIN_GIT.is_match(query)
}

pub const NO_TERMINAL: &str = "Couldn't open a terminal. Make sure a supported terminal app is installed.";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entries_and_quoting_match_the_reference() {
        assert_eq!(
            desktop_entry("/usr/bin/claude"),
            "[Desktop Entry]\nName=Claude Code URL Handler\nComment=Handle claude-cli:// deep links for Claude Code\nExec=\"/usr/bin/claude\" --handle-uri %u\nType=Application\nNoDisplay=true\nMimeType=x-scheme-handler/claude-cli;\n"
        );
        assert_eq!(windows_reg_adds("C:\\c.exe")[2][4], "\"C:\\c.exe\" --handle-uri \"%1\"");
        assert_eq!(cmd_quote("a\"b%c\\\\"), "\"abc\\\\\\\\\"");
        assert_eq!(powershell_quote("C:\\it's").unwrap(), "'C:\\it''s'");
        assert!(refuses_plugin_git("/plugin install github.com/acme/x"));
        assert!(refuses_plugin_git("/marketplace i git@host:x"));
        assert!(!refuses_plugin_git("/plugin install foo@bar"));
        assert!(!refuses_plugin_git("/plugin install --scope a/b"));
        let plain = vec!["--deep-link-origin".to_string()];
        let (args, cwd) = linux_args("xterm", "/c", Some("/w"), &plain, &plain);
        assert_eq!((args, cwd), (vec!["-e".to_string(), "/c".into(), "--deep-link-origin".into()], Some("/w".to_string())));
    }
}
