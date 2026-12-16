use std::sync::Mutex;

pub(crate) const INSTALL_GUIDE: &str = "https://code.claude.com/docs/en/vs-code#install-the-extension";
const EXTENSION_ID: &str = "anthropic.claude-code";
const STDERR_CAP: usize = 500;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Output {
    pub code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    pub spawn_error: Option<String>,
}

pub(crate) trait Runner: Send + Sync {
    fn run(&self, program: &str, args: &[&str]) -> Output;
}

pub(crate) struct System;

impl Runner for System {
    fn run(&self, program: &str, args: &[&str]) -> Output {
        let mut command = crate::platform::command(program);
        command.args(args).stdin(std::process::Stdio::null());
        if cfg!(target_os = "linux") {
            command.env("DISPLAY", "").env("WAYLAND_DISPLAY", "");
        }
        match command.output() {
            Ok(output) => Output {
                code: output.status.code(),
                stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
                stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
                spawn_error: None,
            },
            Err(error) => Output { spawn_error: Some(error.to_string()), ..Output::default() },
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct InstallStatus {
    pub installed: bool,
    pub error: Option<String>,
    pub installed_version: Option<String>,
    pub ide_type: String,
    pub previously_installed: bool,
}

static STATUS: Mutex<Option<InstallStatus>> = Mutex::new(None);

pub(crate) fn status() -> Option<InstallStatus> {
    STATUS.lock().unwrap_or_else(|error| error.into_inner()).clone()
}

fn record(status: &InstallStatus) {
    *STATUS.lock().unwrap_or_else(|error| error.into_inner()) = Some(status.clone());
}

pub(crate) fn skip_reason() -> Option<&'static str> {
    if crate::env_registry::env_bool("CLAUDE_CODE_IDE_SKIP_AUTO_INSTALL") {
        return Some("CLAUDE_CODE_IDE_SKIP_AUTO_INSTALL is set");
    }
    if crate::config::read_global_root().get("autoInstallIdeExtension").and_then(serde_json::Value::as_bool) == Some(false) {
        return Some("the autoInstallIdeExtension setting is off");
    }
    None
}

fn remote_workspace() -> bool {
    crate::env_registry::env_bool("CLAUDE_CODE_REMOTE")
}

fn tools(ide: &str) -> Option<&'static [&'static str]> {
    match ide {
        "vscode" => Some(&["code", "codium"]),
        "cursor" => Some(&["cursor"]),
        "windsurf" => Some(&["windsurf", "devin"]),
        _ => None,
    }
}

pub(crate) fn basename(path: &str) -> &str {
    path.rsplit(['/', '\\']).next().unwrap_or(path)
}

#[cfg(not(target_os = "macos"))]
fn parent_app_tool(_runner: &dyn Runner) -> Option<String> {
    None
}

#[cfg(target_os = "macos")]
fn parent_app_tool(runner: &dyn Runner) -> Option<String> {
    const APPS: [(&str, &str); 6] = [
        ("Visual Studio Code.app", "code"),
        ("Cursor.app", "cursor"),
        ("Windsurf.app", "windsurf"),
        ("Devin.app", "devin"),
        ("Visual Studio Code - Insiders.app", "code"),
        ("VSCodium.app", "codium"),
    ];
    let mut pid = std::os::unix::process::parent_id();
    for _ in 0..10 {
        if pid <= 1 {
            break;
        }
        let command = runner.run("ps", &["-o", "command=", "-p", &pid.to_string()]).stdout.trim().to_string();
        if !command.is_empty() {
            for (app, tool) in APPS {
                if let Some(at) = command.find(&format!("{app}/Contents/MacOS/")) {
                    return Some(format!("{}/Contents/Resources/app/bin/{tool}", &command[..at + app.len()]));
                }
            }
        }
        let parent = runner.run("ps", &["-o", "ppid=", "-p", &pid.to_string()]).stdout.trim().to_string();
        match parent.parse() {
            Ok(next) => pid = next,
            Err(_) => break,
        }
    }
    None
}

fn cli(runner: &dyn Runner, ide: &str) -> Option<String> {
    tools_cli(runner, tools(ide)?)
}

pub(crate) fn kind_of(name: &str) -> Option<&'static str> {
    let name = name.to_lowercase();
    if name.contains("windsurf") || name.contains("devin") {
        return Some("windsurf");
    }
    if name.contains("cursor") {
        return Some("cursor");
    }
    let vscode = ["vscode", "vs code", "visual studio code", "vscodium", "code - oss"];
    (!name.contains("insiders") && vscode.iter().any(|known| name.contains(known))).then_some("vscode")
}

pub(crate) fn named_cli(runner: &dyn Runner, ide: &str, name: &str) -> Option<String> {
    let names: &[&str] = match ide {
        "vscode" if name.to_lowercase().contains("vscodium") => &["codium"],
        "vscode" => &["code"],
        _ => tools(ide)?,
    };
    tools_cli(runner, names)
}

fn tools_cli(runner: &dyn Runner, names: &[&str]) -> Option<String> {
    if let Some(path) = parent_app_tool(runner) {
        if names.contains(&basename(&path)) && std::path::Path::new(&path).exists() {
            return Some(path);
        }
    }
    Some(format!("{}{}", names[0], if cfg!(windows) { ".cmd" } else { "" }))
}

fn installed_version(runner: &dyn Runner, cli: &str) -> Option<String> {
    let listed = runner.run(cli, &["--list-extensions", "--show-versions"]);
    listed.stdout.lines().find_map(|line| {
        let (id, version) = line.split_once('@')?;
        (id == EXTENSION_ID && !version.is_empty()).then(|| version.to_string())
    })
}

fn older_than(version: &str, current: &str) -> bool {
    let parts = |text: &str| -> Vec<u64> {
        text.split(['-', '+']).next().unwrap_or("").split('.').map(|part| part.parse().unwrap_or(0)).collect()
    };
    parts(version) < parts(current)
}

fn failure(cli: &str, output: &Output) -> String {
    let tool = basename(cli);
    let lead = match (&output.spawn_error, output.code) {
        (Some(error), _) => error.clone(),
        (None, None) => format!("The {tool} command couldn't be run or didn't finish"),
        (None, Some(code)) => format!("The {tool} command exited with status {code}"),
    };
    let stderr: String = output.stderr.chars().take(STDERR_CAP).collect::<String>().trim().to_string();
    if !stderr.is_empty() && !lead.contains(&stderr) {
        format!("{lead} {stderr}")
    } else {
        lead
    }
}

pub(crate) fn install(runner: &dyn Runner, ide: &str) -> InstallStatus {
    let outcome = (|| -> Result<(Option<String>, bool), String> {
        let Some(cli) = cli(runner, ide).filter(|_| crate::tui::ask_queue::ide::is_vscode(Some(ide))) else {
            return Ok((None, false));
        };
        let mut version = installed_version(runner, &cli);
        let previously = version.is_some();
        if version.as_deref().is_none_or(|version| older_than(version, crate::config::VERSION)) {
            std::thread::sleep(std::time::Duration::from_millis(500));
            let output = runner.run(&cli, &["--force", "--install-extension", EXTENSION_ID]);
            if output.code != Some(0) {
                return Err(failure(&cli, &output));
            }
            version = Some(crate::config::VERSION.to_string());
        }
        Ok((version, previously))
    })();
    let status = match outcome {
        Ok((installed_version, previously_installed)) => {
            if crate::config::read_global_root().get("diffTool").is_none_or(serde_json::Value::is_null) {
                crate::config::set_global_path(&["diffTool"], Some(serde_json::json!("auto")));
            }
            InstallStatus { installed: true, error: None, installed_version, ide_type: ide.to_string(), previously_installed }
        }
        Err(error) => InstallStatus { installed: false, error: Some(error), installed_version: None, ide_type: ide.to_string(), previously_installed: false },
    };
    record(&status);
    status
}

pub(crate) fn install_for_ide(runner: &dyn Runner, ide: &str) -> Option<InstallStatus> {
    if remote_workspace() || skip_reason().is_some() || !crate::tui::ask_queue::ide::is_vscode(Some(ide)) {
        return None;
    }
    let status = install(runner, ide);
    if status.installed {
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let _guard = handle.enter();
            crate::ide::start_auto_connect(true);
        }
    }
    Some(status)
}

pub(crate) fn bold(text: &str) -> String {
    format!("\x1b[1m{text}\x1b[22m")
}

pub(crate) fn outcome_note(ide: &str, status: Option<&InstallStatus>) -> String {
    let name = crate::tui::ask_queue::ide::display_name(Some(ide));
    let strong = bold(&name);
    let guide = format!("To install it yourself, see {INSTALL_GUIDE}");
    match status {
        Some(status) if status.installed => {
            if status.previously_installed {
                format!("The Claude Code extension is installed in {strong}. Reload the {name} window (Developer: Reload Window), then run /ide again.")
            } else {
                format!("Installed the Claude Code extension in {strong}.")
            }
        }
        Some(InstallStatus { error: Some(error), .. }) => format!("Couldn't install the Claude Code extension in {strong}:\n{error}\n{guide}"),
        _ => {
            let reason = skip_reason().or_else(|| remote_workspace().then_some("this session's workspace is remote"));
            let because = reason.map(|reason| format!(" because {reason}")).unwrap_or_default();
            format!("Didn't install the Claude Code extension in {strong}{because}.\n{guide}")
        }
    }
}

pub(crate) fn jetbrains_note(ide: &str) -> String {
    let name = crate::tui::ask_queue::ide::display_name(Some(ide));
    format!(
        "Couldn't find the Claude Code plugin running in {}.\nIf it isn't installed, install it from the JetBrains Marketplace.\nThen {} completely and run /ide again.\nInstallation guide: https://code.claude.com/docs/en/jetbrains#installation",
        bold(&name),
        bold(&format!("restart {name}")),
    )
}

pub(crate) fn installing_text(ide: &str) -> String {
    format!("Installing the Claude Code extension in {}\u{2026}", crate::tui::ask_queue::ide::display_name(Some(ide)))
}

pub(crate) fn still_installing_note(ide: &str) -> String {
    format!(
        "Still installing the Claude Code extension in {}. /status shows the result when it finishes.",
        crate::tui::ask_queue::ide::display_name(Some(ide))
    )
}

pub(crate) fn status_row(status: Option<&InstallStatus>, connected: Option<Option<&str>>) -> Option<(String, bool)> {
    let status = status.filter(|status| !(status.error.is_some() && connected.is_some()))?;
    let name = crate::tui::ask_queue::ide::display_name(Some(&status.ide_type));
    let kind = if crate::tui::ask_queue::ide::is_jetbrains(Some(&status.ide_type)) { "plugin" } else { "extension" };
    if let Some(error) = &status.error {
        return Some((format!("Couldn't install the Claude Code {kind} in {name}: {error}\nTo install it yourself, see {INSTALL_GUIDE}"), true));
    }
    if !status.installed {
        return None;
    }
    let version = status.installed_version.as_deref().unwrap_or("undefined");
    Some(match connected {
        Some(server) if server != Some(version) => (
            format!("Connected to {name} {kind} version {version} (server version: {})", server.unwrap_or("undefined")),
            false,
        ),
        Some(_) => (format!("Connected to {name} {kind} version {version}"), false),
        None => (format!("Installed {name} {kind}"), false),
    })
}

pub(crate) fn status_line() -> Option<(String, bool)> {
    if remote_workspace() {
        return None;
    }
    let (link, name, _) = crate::ide::footer_status();
    let connected = (link == crate::ide::Status::Connected).then(|| crate::mcp::server_version(crate::mcp::IDE_SERVER));
    let install = status();
    if install.as_ref().is_some_and(|status| !(status.error.is_some() && connected.is_some())) {
        return status_row(install.as_ref(), connected.as_ref().map(Option::as_deref));
    }
    if link != crate::ide::Status::None {
        let terminal = crate::terminal_io::terminal();
        let shown = name.map(|name| name.replace("Windsurf", "Devin Desktop").replace("windsurf", "Devin Desktop"))
            .or_else(|| crate::ide::supported_terminal().then(|| crate::tui::ask_queue::ide::display_name(terminal.as_deref())))
            .unwrap_or_else(|| "IDE".into());
        return Some(if link == crate::ide::Status::Connected {
            (format!("Connected to {shown} extension"), false)
        } else {
            (format!("Not connected to {shown}"), true)
        });
    }
    crate::tui::ask_queue::ide::is_vscode(crate::terminal_io::terminal().as_deref())
        .then(|| (format!("Not connected. To install the Claude Code extension yourself, see {INSTALL_GUIDE}"), false))
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fake {
        listed: &'static str,
        install_code: Option<i32>,
        calls: Mutex<Vec<String>>,
    }

    impl Runner for Fake {
        fn run(&self, program: &str, args: &[&str]) -> Output {
            self.calls.lock().unwrap().push(format!("{program} {}", args.join(" ")));
            match args.first().copied() {
                Some("--list-extensions") => Output { code: Some(0), stdout: self.listed.into(), ..Output::default() },
                Some("--force") => Output { code: self.install_code, stderr: "boom".into(), ..Output::default() },
                _ => Output { code: Some(1), ..Output::default() },
            }
        }
    }

    #[test]
    fn a_missing_extension_is_installed_and_a_failure_names_the_tool() {
        let tool = if cfg!(windows) { "cursor.cmd" } else { "cursor" };
        let fake = Fake { listed: "ms-python.python@1.0.0\n", install_code: Some(0), calls: Mutex::new(Vec::new()) };
        let status = install(&fake, "cursor");
        assert!(status.installed && !status.previously_installed);
        assert_eq!(status.installed_version.as_deref(), Some(crate::config::VERSION));
        assert!(fake.calls.lock().unwrap().iter().any(|call| *call == format!("{tool} --force --install-extension anthropic.claude-code")));
        assert_eq!(outcome_note("cursor", Some(&status)), "Installed the Claude Code extension in \x1b[1mCursor\x1b[22m.");

        let current = Fake { listed: "anthropic.claude-code@99.0.0\n", install_code: Some(0), calls: Mutex::new(Vec::new()) };
        let status = install(&current, "cursor");
        assert!(status.installed && status.previously_installed);
        assert!(!current.calls.lock().unwrap().iter().any(|call| call.contains("--install-extension")));

        let failing = Fake { listed: "", install_code: Some(2), calls: Mutex::new(Vec::new()) };
        let status = install(&failing, "cursor");
        assert_eq!(status.error, Some(format!("The {tool} command exited with status 2 boom")));
        assert_eq!(
            status_row(Some(&status), None),
            Some((format!("Couldn't install the Claude Code extension in Cursor: The {tool} command exited with status 2 boom\nTo install it yourself, see {INSTALL_GUIDE}"), true))
        );
    }
}
