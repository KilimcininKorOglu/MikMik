use crate::util::string_enum;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use super::{platform, which, Platform};

/// Parse an editor command into argv, without passing either it or the file to a shell.
pub(crate) fn editor_words(command: &str) -> Vec<String> {
    #[cfg(unix)]
    if command.contains(['\'', '"', '\\']) {
        return shlex::split(command).filter(|words| !words.is_empty()).unwrap_or_else(|| vec![command.to_owned()]);
    }
    command.split_whitespace().map(str::to_owned).collect()
}

pub(crate) const NO_SHELL: &str = "Claude Code on Windows requires either Git for Windows (for bash) or PowerShell. Install one of:\n  - Git for Windows: https://git-scm.com/downloads/win\n  - PowerShell 7: https://aka.ms/powershell\nOr set CLAUDE_CODE_GIT_BASH_PATH to your bash.exe location.";

pub(crate) const NO_SHELL_TOOL: &str = "Claude Code on Windows requires a shell tool. Git Bash was not found and the PowerShell tool is disabled (CLAUDE_CODE_USE_POWERSHELL_TOOL=0).\n  - Install Git for Windows: https://git-scm.com/downloads/win, or\n  - Remove CLAUDE_CODE_USE_POWERSHELL_TOOL from your environment or settings.";

pub(crate) const INSTALL_GIT: &str = "Install Git for Windows (https://git-scm.com/downloads/win)";

pub(crate) const PUT_PROGRAM_IN_COMMAND: &str = "put the program in \"command\" and its arguments in \"args\", or set \"shell\" to \"powershell\" on a command written for PowerShell";

/// 2.1.341 (346 pool @84,930,362): the refusal for a Bash command whose
/// backslashes a `PreToolUse` hook doubled. Since 2.1.340 the command reaches
/// Git Bash as written, so the doubled form names other paths.
pub(crate) const HOOK_DOUBLED_BACKSLASHES: &str = "This didn't run, because a hook doubles backslashes. Ask the user to remove that workaround. Claude Code no longer needs it, and the doubled command could change or delete the wrong files. Commands without backslashes still run.";

/// Whether a hook's rewrite of a Bash `command` is the model's command with
/// every backslash doubled. Only Git Bash on Windows reads it so; elsewhere,
/// and for a command with no backslash, nothing changes.
pub(crate) fn hook_doubled_backslashes(on: Platform, original: &str, rewritten: &str) -> bool {
    if on != Platform::Windows || rewritten.len() <= original.len() {
        return false;
    }
    let mut output = rewritten.bytes();
    original.bytes().all(|byte| output.next() == Some(byte) && (byte != b'\\' || output.next() == Some(b'\\')))
        && output.next().is_none()
}

string_enum! {
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(crate) enum ShellKind {
        Bash = "bash",
        PowerShell = "powershell",
    }
}

pub(crate) fn default_shell() -> ShellKind {
    if platform() != Platform::Windows || git_bash().is_some() { ShellKind::Bash } else { ShellKind::PowerShell }
}

pub(crate) fn bash_tool_available() -> bool {
    platform() != Platform::Windows || git_bash().is_some()
}

pub(crate) fn powershell_tool_enabled() -> bool {
    let set = crate::config::env_flag("CLAUDE_CODE_USE_POWERSHELL_TOOL");
    if platform() != Platform::Windows {
        return set == Some(true);
    }
    if let Some(set) = set {
        return set;
    }
    if git_bash().is_none() {
        return true;
    }
    matches!(crate::config::growthbook_feature("tengu_cobalt_ridge"), Some(serde_json::Value::Bool(true)))
}

pub(crate) fn startup_check() -> Result<(), &'static str> {
    if platform() != Platform::Windows {
        return Ok(());
    }
    match git_bash() {
        Some(bash) => {
            crate::runtime_env::set_var("SHELL", bash);
            crate::skills::debug_log_line(&format!("Using bash path: \"{}\"", bash.display()));
            Ok(())
        }
        None => {
            crate::skills::debug_log_line("Git Bash not found; BashTool will be unavailable");
            if !powershell_tool_enabled() {
                return Err(NO_SHELL_TOOL);
            }
            if powershell().is_none() {
                return Err(NO_SHELL);
            }
            Ok(())
        }
    }
}

pub(crate) fn git_bash() -> Option<&'static Path> {
    static BASH: LazyLock<Option<PathBuf>> = LazyLock::new(|| {
        if platform() != Platform::Windows {
            return None;
        }
        let configured = crate::runtime_env::var("CLAUDE_CODE_GIT_BASH_PATH").ok().filter(|path| !path.is_empty());
        git_bash_path(configured.as_deref(), &|path| Path::new(path).exists(), || which("git"), &|warning| {
            crate::skills::debug_log_at("WARN", warning)
        })
        .map(PathBuf::from)
    });
    BASH.as_deref()
}

fn git_bash_path(configured: Option<&str>, exists: &dyn Fn(&str) -> bool, git_on_path: impl FnOnce() -> Option<PathBuf>, warn: &dyn Fn(&str)) -> Option<String> {
    if let Some(path) = configured {
        let base = path.rsplit(['\\', '/']).next().unwrap_or(path).to_ascii_lowercase();
        let named = ["bash.exe", "sh.exe", "bash", "sh"].contains(&base.as_str());
        if named && win32_is_absolute(path) && exists(path) {
            return Some(path.to_string());
        }
        let why = if named { "not found, or not a fixed absolute path" } else { "is not a bash/sh binary" };
        warn(&format!("CLAUDE_CODE_GIT_BASH_PATH \"{path}\" {why}; falling back to auto-detection"));
    }
    for stock in ["C:\\Program Files\\Git\\bin\\bash.exe", "C:\\Program Files (x86)\\Git\\bin\\bash.exe"] {
        if exists(stock) {
            return Some(stock.to_string());
        }
    }
    // PATH may include offline drives. Only search it after the configured
    // shell and both stock installations have been ruled out.
    let git = git_on_path()?;
    let dir = git.to_str()?.rsplit_once(['\\', '/'])?.0;
    let beside = dir.rsplit_once(['\\', '/'])?.0;
    let candidate = format!("{beside}\\bin\\bash.exe");
    exists(&candidate).then_some(candidate)
}

pub(crate) fn win32_is_absolute(path: impl AsRef<[u8]>) -> bool {
    let bytes = path.as_ref();
    match bytes.first() {
        Some(b'\\' | b'/') => true,
        Some(drive) => bytes.len() > 2 && drive.is_ascii_alphabetic() && bytes[1] == b':' && matches!(bytes[2], b'\\' | b'/'),
        None => false,
    }
}

pub(crate) fn drive_rooted(path: &str) -> bool {
    let bytes = path.as_bytes();
    bytes.len() >= 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' && matches!(bytes[2], b'\\' | b'/') && !matches!(bytes.get(3), Some(b'\\' | b'/'))
}

pub(crate) fn system_root() -> String {
    crate::runtime_env::var("SYSTEMROOT").ok().filter(|root| drive_rooted(root)).unwrap_or_else(|| "C:\\Windows".to_string())
}

pub(crate) fn powershell_args() -> Vec<&'static str> {
    let mut args = vec!["-NoProfile", "-NonInteractive"];
    if crate::runtime_env::var_os("CLAUDE_CODE_POWERSHELL_RESPECT_EXECUTION_POLICY").is_none_or(|value| value.is_empty()) {
        args.extend(["-ExecutionPolicy", "Bypass"]);
    }
    args
}

pub(crate) fn powershell() -> Option<&'static Path> {
    static POWERSHELL: LazyLock<Option<PathBuf>> = LazyLock::new(find_powershell);
    POWERSHELL.as_deref()
}

#[cfg(windows)]
pub(crate) fn installed_pwsh() -> Option<&'static Path> {
    static CORE: LazyLock<Option<PathBuf>> = LazyLock::new(|| {
        let root = super::registry::local_machine_string(r"SOFTWARE\Microsoft\Windows\CurrentVersion", "ProgramFilesDir")?;
        Some(PathBuf::from(root).join(r"PowerShell\7\pwsh.exe"))
    });
    CORE.as_deref()
}

fn find_powershell() -> Option<PathBuf> {
    let windows = platform() == Platform::Windows;
    let mut pwsh = which("pwsh");
    if let Some(found) = pwsh.as_ref().filter(|found| windows && store_alias(found)) {
        if let Some(target) = alias_target(found) {
            return Some(target);
        }
        pwsh = None;
    }
    if let Some(found) = pwsh {
        if platform() == Platform::Linux {
            let real = crate::platform::canonicalize(&found).unwrap_or_else(|_| found.clone());
            if found.starts_with("/snap/") || real.starts_with("/snap/") {
                let installed = ["/opt/microsoft/powershell/7/pwsh", "/usr/bin/pwsh"].into_iter().map(PathBuf::from).find(|path| path.is_file());
                if let Some(installed) = installed {
                    let real = crate::platform::canonicalize(&installed).unwrap_or_else(|_| installed.clone());
                    if !installed.starts_with("/snap/") && !real.starts_with("/snap/") {
                        return Some(installed);
                    }
                }
            }
        }
        return Some(found);
    }
    if windows {
        let var = |name: &str| crate::runtime_env::var(name).ok().filter(|value| drive_rooted(value));
        let file = |path: PathBuf| path.is_file().then_some(path);
        let program_files = var("ProgramFiles").and_then(|dir| file(Path::new(&dir).join("PowerShell").join("7").join("pwsh.exe")));
        let store = var("LOCALAPPDATA").and_then(|dir| alias_target(&Path::new(&dir).join("Microsoft").join("WindowsApps").join("pwsh.exe")));
        let dotnet = var("USERPROFILE").and_then(|dir| file(Path::new(&dir).join(".dotnet").join("tools").join("pwsh.exe")));
        if let Some(found) = program_files.or(store).or(dotnet) {
            return Some(found);
        }
        let desktop = Path::new(&system_root()).join("System32").join("WindowsPowerShell").join("v1.0").join("powershell.exe");
        if desktop.is_file() {
            return Some(desktop);
        }
    }
    which("powershell")
}

fn store_alias(path: &Path) -> bool {
    let lower = path.to_string_lossy().to_lowercase();
    let parts: Vec<&str> = lower.split(['\\', '/']).filter(|part| !part.is_empty()).collect();
    parts.len() >= 3 && parts[parts.len() - 2] == "windowsapps" && parts[parts.len() - 3] == "microsoft"
}

fn alias_target(path: &Path) -> Option<PathBuf> {
    let target = read_link(path)?;
    drive_rooted(&target.to_string_lossy()).then_some(target).filter(|target| target.is_file())
}

#[cfg(windows)]
fn read_link(path: &Path) -> Option<PathBuf> {
    std::fs::read_link(path).ok().or_else(|| super::reparse::app_exec_link_target(path))
}

#[cfg(not(windows))]
fn read_link(path: &Path) -> Option<PathBuf> {
    std::fs::read_link(path).ok()
}

pub(crate) fn node_shell(command: &str) -> std::process::Command {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let comspec = crate::runtime_env::var("ComSpec").ok().filter(|value| !value.is_empty()).unwrap_or_else(|| "cmd.exe".to_string());
        let mut child = crate::runtime_env::command(&comspec);
        if is_cmd(&comspec) {
            child.raw_arg(format!("/d /s /c \"{command}\""));
        } else {
            child.arg("-c").arg(command);
        }
        child
    }
    #[cfg(not(windows))]
    {
        let mut child = crate::platform::command("/bin/sh");
        child.arg("-c").arg(command);
        child
    }
}

pub(crate) fn node_shell_async(command: &str) -> tokio::process::Command {
    tokio::process::Command::from(node_shell(command))
}

#[cfg(windows)]
fn is_cmd(shell: &str) -> bool {
    let base = shell.rsplit('\\').next().unwrap_or(shell).to_ascii_lowercase();
    base == "cmd" || base == "cmd.exe"
}

pub(crate) fn node_shell_program() -> String {
    if cfg!(windows) {
        crate::runtime_env::var("ComSpec").ok().filter(|value| !value.is_empty()).unwrap_or_else(|| "cmd.exe".to_string())
    } else {
        "/bin/sh".to_string()
    }
}

pub(crate) fn bash_hook_shell(command: &str) -> Result<std::process::Command, BashMissing> {
    if platform() != Platform::Windows {
        return Ok(node_shell(command));
    }
    let bash = git_bash().ok_or(BashMissing)?;
    let mut child = crate::platform::command(bash);
    child.arg("-c").arg(run_sh_scripts_with_bash(command));
    if let Some(dir) = bash.parent() {
        let path = crate::runtime_env::var_os("PATH").unwrap_or_default();
        let mut joined = dir.as_os_str().to_os_string();
        if !path.is_empty() {
            joined.push(";");
            joined.push(&path);
        }
        child.env("PATH", joined);
    }
    Ok(child)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct BashMissing;

pub(crate) fn display_command_shell(command: &str, env: &mut std::collections::HashMap<String, String>) -> Option<std::process::Command> {
    if platform() != Platform::Windows {
        return Some(node_shell(command));
    }
    if let Some(bash) = git_bash() {
        if let Some(dir) = bash.parent() {
            let key = env.keys().find(|key| key.eq_ignore_ascii_case("PATH")).cloned().unwrap_or_else(|| "PATH".to_string());
            let dir = dir.display().to_string();
            let joined = match env.get(&key).filter(|path| !path.is_empty()) {
                Some(path) => format!("{dir};{path}"),
                None => dir,
            };
            env.insert(key, joined);
        }
        let mut child = crate::platform::command(bash);
        child.arg("-c").arg(run_sh_scripts_with_bash(command));
        return Some(child);
    }
    let script = ["CLAUDE_PROJECT_DIR", "CLAUDE_PLUGIN_ROOT", "CLAUDE_PLUGIN_DATA"]
        .iter()
        .fold(command.to_string(), |text, name| text.replace(&format!("${{{name}}}"), &format!("${{env:{name}}}")));
    let mut child = crate::platform::command(powershell()?);
    child.args(powershell_args()).arg("-Command").arg(script);
    Some(child)
}

pub(crate) fn run_sh_scripts_with_bash(command: &str) -> String {
    let trimmed = command.trim();
    let chars: Vec<char> = trimmed.chars().collect();
    let mut first = String::new();
    let mut at = 0;
    while at < chars.len() {
        let ch = chars[at];
        if ch == '"' || ch == '\'' {
            match chars[at + 1..].iter().position(|&next| next == ch) {
                Some(offset) => {
                    first.extend(&chars[at + 1..at + 1 + offset]);
                    at += offset + 2;
                }
                None => {
                    first.extend(&chars[at + 1..]);
                    break;
                }
            }
        } else if ch == '\\' && at + 1 < chars.len() {
            first.push(chars[at + 1]);
            at += 2;
        } else if ch.is_whitespace() {
            break;
        } else {
            first.push(ch);
            at += 1;
        }
    }
    if first.ends_with(".sh") { format!("bash {command}") } else { command.to_string() }
}

pub(crate) fn to_posix_path(path: &str) -> String {
    if path.starts_with("\\\\") {
        return path.replace('\\', "/");
    }
    let bytes = path.as_bytes();
    if bytes.len() >= 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' && matches!(bytes[2], b'\\' | b'/') {
        return format!("/{}{}", (bytes[0] as char).to_ascii_lowercase(), path[2..].replace('\\', "/"));
    }
    path.replace('\\', "/")
}

pub(crate) fn from_posix_path(path: &str) -> String {
    if path.starts_with("//") {
        return path.replace('/', "\\");
    }
    let drive_rest = |rest: &str| -> Option<(char, String)> {
        let mut chars = rest.chars();
        let drive = chars.next().filter(char::is_ascii_alphabetic)?;
        let after = chars.as_str();
        (after.is_empty() || after.starts_with('/')).then(|| (drive.to_ascii_uppercase(), after.to_string()))
    };
    let converted = path
        .strip_prefix("/cygdrive/")
        .and_then(drive_rest)
        .or_else(|| path.strip_prefix('/').and_then(drive_rest));
    match converted {
        Some((drive, rest)) => format!("{drive}:{}", if rest.is_empty() { "\\".to_string() } else { rest.replace('/', "\\") }),
        None => path.replace('/', "\\"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_hook_that_doubles_every_backslash_is_caught_only_on_windows() {
        let original = r"rm -rf C:\work\build\out";
        let doubled = r"rm -rf C:\\work\\build\\out";
        assert!(hook_doubled_backslashes(Platform::Windows, original, doubled));
        assert!(!hook_doubled_backslashes(Platform::Linux, original, doubled));
        assert!(!hook_doubled_backslashes(Platform::Macos, original, doubled));
        assert!(!hook_doubled_backslashes(Platform::Windows, original, original));
        assert!(!hook_doubled_backslashes(Platform::Windows, "ls -la", "ls -la"));
        assert!(!hook_doubled_backslashes(Platform::Windows, r"echo a\b", r"echo a\\b; rm x"));
        assert!(!hook_doubled_backslashes(Platform::Windows, r"echo a\b\c", r"echo a\\b\c"));
        assert!(hook_doubled_backslashes(Platform::Windows, r"printf '\\n'", r"printf '\\\\n'"));
    }

    #[test]
    fn git_bash_prefers_a_fixed_absolute_bash_binary() {
        let quiet = |_: &str| {};
        let present = |path: &str| path == "C:\\Tools\\bash.exe" || path == "C:\\Program Files\\Git\\bin\\bash.exe";
        let offline = || panic!("a known shell must not consult the network PATH");
        assert_eq!(git_bash_path(Some("C:\\Tools\\bash.exe"), &present, offline, &quiet).as_deref(), Some("C:\\Tools\\bash.exe"));
        assert_eq!(git_bash_path(Some("C:\\Tools\\zsh.exe"), &present, offline, &quiet).as_deref(), Some("C:\\Program Files\\Git\\bin\\bash.exe"));
        assert_eq!(git_bash_path(Some("bash"), &present, offline, &quiet).as_deref(), Some("C:\\Program Files\\Git\\bin\\bash.exe"));
        let only_beside = |path: &str| path == "D:\\Git\\bin\\bash.exe";
        assert_eq!(git_bash_path(None, &only_beside, || Some("D:\\Git\\cmd\\git.exe".into()), &quiet).as_deref(), Some("D:\\Git\\bin\\bash.exe"));
        assert_eq!(git_bash_path(None, &only_beside, || None, &quiet), None);
    }

    #[test]
    fn a_passed_over_git_bash_path_says_why() {
        let said = std::cell::RefCell::new(Vec::new());
        let warn = |text: &str| said.borrow_mut().push(text.to_string());
        git_bash_path(Some("C:\\Tools\\zsh.exe"), &|_| false, || None, &warn);
        git_bash_path(Some("bash.exe"), &|_| false, || None, &warn);
        assert_eq!(
            *said.borrow(),
            [
                "CLAUDE_CODE_GIT_BASH_PATH \"C:\\Tools\\zsh.exe\" is not a bash/sh binary; falling back to auto-detection",
                "CLAUDE_CODE_GIT_BASH_PATH \"bash.exe\" not found, or not a fixed absolute path; falling back to auto-detection",
            ]
        );
    }

    #[test]
    fn sh_scripts_run_through_bash() {
        assert_eq!(run_sh_scripts_with_bash("./hook.sh --fast"), "bash ./hook.sh --fast");
        assert_eq!(run_sh_scripts_with_bash("'my dir/hook.sh' x"), "bash 'my dir/hook.sh' x");
        assert_eq!(run_sh_scripts_with_bash("node hook.sh"), "node hook.sh");
    }

    #[test]
    fn windows_and_git_bash_paths_convert_both_ways() {
        assert_eq!(to_posix_path("C:\\Users\\me\\x"), "/c/Users/me/x");
        assert_eq!(to_posix_path("\\\\host\\share\\f"), "//host/share/f");
        assert_eq!(from_posix_path("/c/Users/me"), "C:\\Users\\me");
        assert_eq!(from_posix_path("/cygdrive/d"), "D:\\");
        assert_eq!(from_posix_path("//host/share"), "\\\\host\\share");
        assert_eq!(from_posix_path("/usr/bin"), "\\usr\\bin");
    }
}
