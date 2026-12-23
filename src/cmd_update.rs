use std::cmp::Ordering;
use std::io::{IsTerminal, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::LazyLock;

use serde_json::Value;

use crate::config::{self, MIKMIK_VERSION as VERSION};
use crate::platform::{platform, Platform};
use crate::updater::{self, Version};

const PACKAGE: &str = "@anthropic-ai/claude-code";
const HOMEBREW_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
const NPM_VIEW_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

struct Style(bool);

impl Style {
    fn wrap(&self, open: &str, close: &str, text: &str) -> String {
        if !self.0 || text.is_empty() {
            return text.to_string();
        }
        format!("{open}{}{close}", text.replace('\n', &format!("{close}\n{open}")))
    }
    fn yellow(&self, text: &str) -> String {
        self.wrap("\x1b[33m", "\x1b[39m", text)
    }
    fn green(&self, text: &str) -> String {
        self.wrap("\x1b[32m", "\x1b[39m", text)
    }
    fn red(&self, text: &str) -> String {
        self.wrap("\x1b[31m", "\x1b[39m", text)
    }
    fn bold(&self, text: &str) -> String {
        self.wrap("\x1b[1m", "\x1b[22m", text)
    }
    fn dim(&self, text: &str) -> String {
        self.wrap("\x1b[2m", "\x1b[22m", text)
    }
}

fn out(text: &str) {
    let mut stdout = std::io::stdout().lock();
    let _ = stdout.write_all(text.as_bytes());
    let _ = stdout.flush();
}

fn err(text: &str) {
    let _ = std::io::stderr().lock().write_all(text.as_bytes());
}

fn warn(text: &str) -> String {
    crate::cli_mark(crate::CliGlyph::Warning, text)
}

fn fail(text: &str, old: &str) -> String {
    crate::cli_mark_or(crate::CliGlyph::Cross, text, old)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum InstallType {
    NpmLocal,
    NpmGlobal,
    PackageManager,
    Native,
}

impl InstallType {
    fn name(self) -> &'static str {
        match self {
            InstallType::NpmLocal => "npm-local",
            InstallType::NpmGlobal => "npm-global",
            InstallType::PackageManager => "package-manager",
            InstallType::Native => "native",
        }
    }

    fn method(self) -> &'static str {
        match self {
            InstallType::NpmLocal => "local",
            InstallType::NpmGlobal => "global",
            InstallType::Native => "native",
            InstallType::PackageManager => "unknown",
        }
    }
}

struct Installation {
    kind: &'static str,
    path: String,
}

struct Issue {
    issue: String,
    fix: String,
}

struct Diagnosis {
    kind: InstallType,
    package_manager: Option<&'static str>,
    config_install_method: String,
    multiple: Vec<Installation>,
    warnings: Vec<Issue>,
}

fn home() -> PathBuf {
    crate::platform::home_dir().unwrap_or_default()
}

const BINARY: &str = if cfg!(windows) { "mikmik.exe" } else { "mikmik" };

/// The file that `install.sh` and `install.ps1` write by default. The `claude`
/// command beside it belongs to Claude Code.
fn launcher() -> PathBuf {
    let dir = if cfg!(windows) {
        let local = crate::runtime_env::var_os("LOCALAPPDATA").filter(|dir| !dir.is_empty()).map(PathBuf::from);
        local.unwrap_or_else(|| home().join("AppData").join("Local")).join("mikmik").join("bin")
    } else {
        home().join(".local").join("bin")
    };
    dir.join(BINARY)
}

/// Whether the `mikmik` on the `PATH` is `file` or a link to it.
fn on_path_as_mikmik(file: &Path) -> bool {
    crate::platform::which(BINARY)
        .and_then(|found| crate::platform::canonicalize(found).ok())
        .is_some_and(|found| crate::platform::canonicalize(file).is_ok_and(|file| file == found))
}

/// The `mikmik` command that the installation checks look at. The install
/// scripts accept any directory, so a running `mikmik` is that command itself.
/// So is a program with another name that `mikmik` links to, as in the npm
/// package.
fn installed_command(exe: &str) -> PathBuf {
    let running = Path::new(exe);
    if running.file_name().is_some_and(|name| name == BINARY) || on_path_as_mikmik(running) {
        running.to_path_buf()
    } else {
        launcher()
    }
}

pub(crate) fn running_command() -> PathBuf {
    installed_command(&exec_path())
}

/// `dir` with the home directory written as `name`.
pub(crate) fn with_home(dir: &Path, name: &str) -> String {
    let home = home();
    match dir.strip_prefix(&home) {
        Ok(rest) if !home.as_os_str().is_empty() => format!("{name}/{}", rest.display()),
        _ => dir.display().to_string(),
    }
}

/// Whether a shell finds `command`, through its own directory or through a link.
pub(crate) fn reachable(command: &Path) -> bool {
    let dir = command.parent().unwrap_or(command);
    let spellings = [dir.display().to_string(), with_home(dir, "~"), with_home(dir, "$HOME")].map(PathBuf::from);
    let same = |entry: &Path, wanted: &Path| {
        entry == wanted || (cfg!(windows) && entry.as_os_str().eq_ignore_ascii_case(wanted.as_os_str()))
    };
    let path = crate::runtime_env::var_os("PATH").unwrap_or_default();
    std::env::split_paths(&path).any(|entry| spellings.iter().any(|wanted| same(&entry, wanted))) || on_path_as_mikmik(command)
}

fn exec_path() -> String {
    std::env::current_exe()
        .map(|path| crate::platform::canonicalize(&path).unwrap_or(path).to_string_lossy().into_owned())
        .unwrap_or_default()
}

pub(crate) fn env_truthy(name: &str) -> bool {
    crate::runtime_env::var(name).is_ok_and(|value| matches!(value.trim().to_lowercase().as_str(), "1" | "true" | "yes" | "on"))
}

fn homebrew(exe: &str) -> bool {
    matches!(platform(), Platform::Macos | Platform::Linux | Platform::Wsl) && exe.contains("/Caskroom/")
}

pub(crate) fn homebrew_cask(exe: &str) -> Option<String> {
    static CASK: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"/Caskroom/([^/]+)/").expect("valid regex"));
    CASK.captures(exe).map(|captures| captures[1].to_string())
}

fn owned_by(families: &[&str], program: &str, args: &[&str], exe: &str) -> bool {
    if platform() != Platform::Linux {
        return false;
    }
    if let Ok(text) = std::fs::read_to_string("/etc/os-release") {
        static ID: LazyLock<regex::Regex> =
            LazyLock::new(|| regex::Regex::new(r#"(?m)^ID=["']?(\S+?)["']?\s*$"#).expect("valid regex"));
        static ID_LIKE: LazyLock<regex::Regex> =
            LazyLock::new(|| regex::Regex::new(r#"(?m)^ID_LIKE=["']?(.+?)["']?\s*$"#).expect("valid regex"));
        let id = ID.captures(&text).map(|captures| captures[1].to_string()).unwrap_or_default();
        let like: Vec<String> = ID_LIKE
            .captures(&text)
            .map(|captures| captures[1].split(' ').map(str::to_string).collect())
            .unwrap_or_default();
        if !families.contains(&id.as_str()) && !like.iter().any(|family| families.contains(&family.as_str())) {
            return false;
        }
    }
    let output = run_with_timeout(program, &args.iter().copied().chain([exe]).collect::<Vec<_>>(), None, std::time::Duration::from_secs(5));
    output.is_some_and(|(code, stdout)| code == 0 && !stdout.is_empty())
}

fn package_manager(exe: &str) -> Option<&'static str> {
    if homebrew(exe) {
        return Some("homebrew");
    }
    static MISE: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"(?i)[/\\]mise[/\\]installs[/\\]").expect("valid regex"));
    static ASDF: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"(?i)[/\\]\.?asdf[/\\]installs[/\\]").expect("valid regex"));
    if MISE.is_match(exe) {
        return Some("mise");
    }
    if ASDF.is_match(exe) {
        return Some("asdf");
    }
    if owned_by(&["arch"], "pacman", &["-Qo"], exe) {
        return Some("pacman");
    }
    if owned_by(&["alpine"], "apk", &["info", "--who-owns"], exe) {
        return Some("apk");
    }
    if owned_by(&["debian"], "dpkg", &["-S"], exe) {
        return Some("deb");
    }
    if owned_by(&["fedora", "rhel", "suse"], "rpm", &["-qf"], exe) {
        return Some("rpm");
    }
    None
}

fn detect(exe: &str) -> (InstallType, Option<&'static str>) {
    let local = format!("{}/local/node_modules/", config::config_dir().to_string_lossy().replace('\\', "/").trim_end_matches('/'));
    if exe.starts_with(&local) {
        (InstallType::NpmLocal, None)
    } else if exe.contains("/node_modules/@anthropic-ai/") {
        (InstallType::NpmGlobal, None)
    } else if let Some(manager) = package_manager(exe) {
        (InstallType::PackageManager, Some(manager))
    } else {
        (InstallType::Native, None)
    }
}

pub(crate) struct CommandRun {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
}

pub(crate) fn run_command(
    program: &str,
    args: &[&str],
    cwd: Option<&Path>,
    env: &[(&str, &str)],
    timeout: std::time::Duration,
) -> Option<CommandRun> {
    let mut command = crate::platform::command(program);
    command
        .args(args)
        .envs(env.iter().copied())
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    if let Some(cwd) = cwd {
        command.current_dir(cwd);
    }
    let run = crate::plugin_market::git_env::run_with_timeout(&mut command, Some(timeout)).ok()?;
    if run.timed_out {
        return None;
    }
    let output = run.output;
    Some(CommandRun {
        code: output.status.code().unwrap_or(1),
        stdout: String::from_utf8_lossy(&output.stdout).trim_end().to_string(),
        stderr: String::from_utf8_lossy(&output.stderr).trim_end().to_string(),
    })
}

fn run_with_timeout(program: &str, args: &[&str], cwd: Option<&Path>, timeout: std::time::Duration) -> Option<(i32, String)> {
    run_command(program, args, cwd, &[], timeout).map(|run| (run.code, run.stdout))
}

pub(crate) fn local_install_exists() -> bool {
    config::config_dir().join("local").join("node_modules").join(".bin").join("claude").exists()
}

fn resolve(base: &Path, target: &Path) -> PathBuf {
    let joined = base.join(target);
    let mut out = PathBuf::new();
    for component in joined.components() {
        match component {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn runnable(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|meta| meta.is_file() && meta.len() > 0 && crate::platform::mode(&meta) & 0o100 != 0)
}

fn npm_global_installation(this: &str, cwd: &Path) -> Option<Installation> {
    let (0, prefix) = run_with_timeout("npm", &["-g", "config", "get", "prefix"], Some(cwd), NPM_VIEW_TIMEOUT)? else {
        return None;
    };
    let prefix = PathBuf::from(prefix.trim());
    if prefix.as_os_str().is_empty() {
        return None;
    }
    let bin = prefix.join("bin").join("claude");
    let package = prefix.join("lib").join("node_modules").join(PACKAGE);
    if std::fs::metadata(&bin).is_err() {
        return package.exists().then(|| Installation { kind: "npm-global-orphan", path: package.display().to_string() });
    }
    let cask = crate::platform::canonicalize(&bin).is_ok_and(|real| real.to_string_lossy().contains("/Caskroom/")) && homebrew(this);
    (!cask && package.exists()).then(|| Installation { kind: "npm-global", path: bin.display().to_string() })
}

fn installations(this: &str) -> Vec<Installation> {
    let home = home();
    let mut found = Vec::new();
    if local_install_exists() {
        found.push(Installation { kind: "npm-local", path: home.join(".claude").join("local").display().to_string() });
    }
    let cwd = std::env::current_dir().unwrap_or_else(|_| home.clone());
    found.extend(npm_global_installation(this, &cwd));
    let launcher = launcher();
    if std::fs::metadata(&launcher).is_ok() {
        found.push(Installation { kind: "native", path: launcher.display().to_string() });
    }
    found
}

fn shell_config_file() -> String {
    let home = home();
    let shell = crate::runtime_env::var("SHELL").unwrap_or_default();
    let file = if shell.contains("zsh") {
        let base = crate::runtime_env::var_os("ZDOTDIR").filter(|dir| !dir.is_empty()).map(PathBuf::from).unwrap_or_else(|| home.clone());
        base.join(".zshrc")
    } else if shell.contains("bash") {
        let name = [".bash_profile", ".bash_login", ".profile"]
            .into_iter()
            .find(|name| home.join(name).exists())
            .unwrap_or(".bash_profile");
        home.join(name)
    } else if shell.contains("fish") {
        home.join(".config/fish/config.fish")
    } else {
        return "your shell config file".to_string();
    };
    file.display().to_string().replacen(&home.display().to_string(), "~", 1)
}

fn shell_config_paths() -> Vec<PathBuf> {
    let home = home();
    let zdotdir = crate::runtime_env::var_os("ZDOTDIR")
        .filter(|dir| !dir.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home.clone());
    let mut paths = vec![zdotdir.join(".zshrc")];
    if platform() == Platform::Macos {
        let bash = [".bash_profile", ".bash_login", ".profile"]
            .into_iter()
            .find(|name| home.join(name).exists())
            .unwrap_or(".bash_profile");
        paths.push(home.join(bash));
        paths.push(home.join(".bashrc"));
    } else {
        paths.push(home.join(".bashrc"));
    }
    paths.push(home.join(".config").join("fish").join("config.fish"));
    paths
}

fn claude_alias() -> Option<String> {
    static ALIAS: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"^\s*alias\s+claude\s*=").expect("valid regex"));
    static QUOTED: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r#"alias\s+claude\s*=\s*["']([^"']+)["']"#).expect("valid regex"));
    static PLAIN: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r"alias\s+claude\s*=\s*([^#\n]+)").expect("valid regex"));
    for path in shell_config_paths() {
        let Ok(text) = std::fs::read_to_string(&path) else { continue };
        for line in text.lines() {
            if !ALIAS.is_match(line) {
                continue;
            }
            if let Some(target) = QUOTED.captures(line).or_else(|| PLAIN.captures(line)) {
                return Some(target[1].trim().to_string());
            }
        }
    }
    None
}

fn alias_target_valid(target: &str) -> bool {
    let expanded = match target.strip_prefix('~') {
        Some(rest) => home().join(rest.trim_start_matches('/')),
        None => PathBuf::from(target),
    };
    std::fs::symlink_metadata(expanded).is_ok_and(|meta| meta.is_file() || meta.file_type().is_symlink())
}

fn local_alias_issue(on_path: bool, alias: Option<&str>, target_valid: bool) -> Option<Issue> {
    if on_path || (alias.is_some() && target_valid) {
        return None;
    }
    Some(match alias {
        Some(target) => Issue {
            issue: "Local installation not accessible".into(),
            fix: format!("Alias exists but points to invalid target: {target}. Update alias: alias claude=\"~/.claude/local/claude\""),
        },
        None => Issue {
            issue: "Local installation not accessible".into(),
            fix: "Create alias: alias claude=\"~/.claude/local/claude\"".into(),
        },
    })
}

fn config_mismatch_issue(kind: InstallType, method: Option<&str>) -> Option<Issue> {
    let shown = method.unwrap_or("not set");
    if kind == InstallType::NpmLocal && method != Some("local") {
        return Some(Issue {
            issue: format!("Running from local installation but config install method is '{shown}'"),
            fix: "Consider using native installation: `mikmik install`".into(),
        });
    }
    if kind == InstallType::Native && method != Some("native") {
        return Some(Issue {
            issue: format!("Running native installation but config install method is '{shown}'"),
            fix: "Run `mikmik install` to update configuration".into(),
        });
    }
    None
}

fn leftover_local_issue(kind: InstallType, local_install: bool) -> Option<Issue> {
    (kind == InstallType::NpmGlobal && local_install).then(|| Issue {
        issue: "Local installation exists but not being used".into(),
        fix: "Consider using native installation: `mikmik install`".into(),
    })
}

fn off_path_issue(command: &Path) -> Option<Issue> {
    let dir = command.parent().filter(|_| !reachable(command))?;
    let fix = if cfg!(windows) {
        "Add it by opening: System Properties \u{2192} Environment Variables \u{2192} Edit User PATH \u{2192} New \u{2192} Add the path above. Then restart your terminal.".to_string()
    } else {
        let file = shell_config_file();
        let exported = with_home(dir, "$HOME");
        format!("Run: echo 'export PATH=\"{exported}:$PATH\"' >> {file} then open a new terminal or run: source {file}")
    };
    Some(Issue { issue: format!("Native installation exists but {} is not in your PATH", with_home(dir, "~")), fix })
}

fn install_warnings(kind: InstallType, method: Option<&str>, command: &Path) -> Vec<Issue> {
    let mut issues = Vec::new();
    if kind == InstallType::Native {
        issues.extend(off_path_issue(command));
    }
    if !env_truthy("DISABLE_INSTALLATION_CHECKS") {
        if let Some(issue) = config_mismatch_issue(kind, method) {
            issues.push(issue);
        }
    }
    if let Some(issue) = leftover_local_issue(kind, local_install_exists()) {
        issues.push(issue);
    }
    if kind == InstallType::NpmLocal {
        let alias = claude_alias();
        if let Some(issue) = local_alias_issue(crate::platform::which("claude").is_some(), alias.as_deref(), alias.as_deref().is_some_and(alias_target_valid)) {
            issues.push(issue);
        }
    }
    issues
}

fn command_errors(command: &Path) -> Vec<String> {
    let dir = command.parent().unwrap_or(command);
    let shown = command.display();
    let mut errors = Vec::new();
    if std::fs::metadata(dir).is_err() {
        errors.push(format!("mikmik command at {shown} missing or broken ({} does not exist)", dir.display()));
    }
    match std::fs::read_link(command) {
        Ok(target) => {
            if !updater::executable(&resolve(dir, &target)) {
                errors.push(format!("mikmik command at {shown} missing or broken (symlink points to {})", target.display()));
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            errors.push(format!("mikmik command at {shown} missing or broken"));
        }
        Err(_) => {
            if !updater::executable(command) {
                errors.push(format!("mikmik command at {shown} missing or broken (not a valid MikMik binary)"));
            }
        }
    }
    errors
}

fn repair_issues(kind: InstallType, command: &Path) -> Vec<Issue> {
    if kind != InstallType::Native || env_truthy("DISABLE_INSTALLATION_CHECKS") {
        return Vec::new();
    }
    let fix = "Run mikmik install to repair the installation.";
    command_errors(command).into_iter().map(|issue| Issue { issue, fix: fix.into() }).collect()
}

fn diagnose(exe: &str, method: Option<&str>, doctor_probes: bool) -> Diagnosis {
    let (kind, package_manager) = detect(exe);
    let multiple = installations(exe);
    let command = installed_command(exe);
    let mut warnings = install_warnings(kind, method, &command);
    warnings.extend(repair_issues(kind, &command));
    if doctor_probes {
        for (issue, fix) in [crate::doctor::keychain_issue(), crate::doctor::sandbox_issue()].into_iter().flatten() {
            warnings.push(Issue { issue, fix });
        }
    }
    if kind == InstallType::Native {
        for install in &multiple {
            match install.kind {
                "npm-global" => warnings.push(Issue {
                    issue: format!("Leftover npm global installation at {}", install.path),
                    fix: format!("Run: npm -g uninstall {PACKAGE}"),
                }),
                "npm-global-orphan" => warnings.push(Issue {
                    issue: format!("Orphaned npm global package at {}", install.path),
                    fix: format!("Run: rm -rf {}", install.path),
                }),
                "npm-local" => warnings.push(Issue {
                    issue: format!("Leftover npm local installation at {}", install.path),
                    fix: format!("Run: rm -rf {}", install.path),
                }),
                _ => {}
            }
        }
    }
    Diagnosis {
        kind,
        package_manager,
        config_install_method: method.unwrap_or("not set").to_string(),
        multiple,
        warnings,
    }
}

fn recorded_method() -> Option<String> {
    config::read_global_root()
        .get("installMethod")
        .and_then(Value::as_str)
        .filter(|method| !method.is_empty())
        .map(str::to_string)
}

fn installation_path(exe: &str) -> String {
    if let Ok(real) = crate::platform::canonicalize(exe) {
        return real.to_string_lossy().into_owned();
    }
    if let Some(found) = crate::platform::which(BINARY) {
        return found.display().to_string();
    }
    let launcher = launcher();
    if std::fs::metadata(&launcher).is_ok() {
        return launcher.display().to_string();
    }
    "native".to_string()
}

fn invoked_binary(exe: &str) -> String {
    if exe.is_empty() { "unknown".to_string() } else { exe.to_string() }
}

pub(crate) struct DoctorFacts {
    pub installation_type: &'static str,
    pub installation_path: String,
    pub invoked_binary: String,
    pub package_manager: Option<&'static str>,
    pub config_install_method: String,
    pub multiple: Vec<(String, String)>,
    pub warnings: Vec<(String, String)>,
}

pub(crate) fn doctor_facts() -> DoctorFacts {
    let exe = exec_path();
    let method = recorded_method();
    let diagnosis = diagnose(&exe, method.as_deref(), true);
    DoctorFacts {
        installation_type: diagnosis.kind.name(),
        installation_path: installation_path(&exe),
        invoked_binary: invoked_binary(&exe),
        package_manager: diagnosis.package_manager,
        config_install_method: diagnosis.config_install_method,
        multiple: diagnosis.multiple.iter().map(|install| (install.kind.to_string(), install.path.clone())).collect(),
        warnings: diagnosis.warnings.into_iter().map(|warning| (warning.issue, warning.fix)).collect(),
    }
}

fn saved_settings() -> config::LoadedSettings {
    let cwd = std::env::current_dir().unwrap_or_else(|_| home());
    config::load_settings(&cwd, None, None, false)
}

fn string_setting(loaded: &config::LoadedSettings, key: &str) -> Option<String> {
    loaded.merged.extra.get(key).and_then(Value::as_str).filter(|value| !value.is_empty()).map(str::to_string)
}

pub(crate) fn saved_channel() -> String {
    string_setting(&saved_settings(), "autoUpdatesChannel")
        .filter(|channel| channel != "latest")
        .unwrap_or_else(|| "latest".into())
}

fn policy_from(loaded: &config::LoadedSettings) -> Policy {
    Policy {
        minimum: string_setting(loaded, "minimumVersion"),
        required_maximum: loaded
            .per_source
            .iter()
            .find(|(name, _)| name == "policySettings")
            .and_then(|(_, value)| value.get("requiredMaximumVersion")?.as_str())
            .filter(|value| !value.is_empty())
            .map(str::to_string),
    }
}

pub(crate) fn policy_refusal(target: &str) -> Option<String> {
    policy_from(&saved_settings()).refusal(target)
}

pub(crate) fn max_version() -> Option<String> {
    max_version_config().0
}

pub(crate) fn running_installation() -> (&'static str, Option<&'static str>) {
    let (kind, manager) = detect(&exec_path());
    (kind.name(), manager)
}

/// Saves the installation method and reports a failed save. Returns whether it
/// was saved.
fn record_method(method: &str, extra: &[(&str, Value)]) -> bool {
    let saved = config::transact_global(|root| {
        if let Some(object) = root.as_object_mut() {
            object.insert("installMethod".into(), Value::String(method.to_string()));
            for (key, value) in extra {
                object.insert((*key).to_string(), value.clone());
            }
        }
        Ok(())
    });
    if let Err(error) = &saved {
        err(&format!("Couldn't save the installation method: {error}\n"));
    }
    saved.is_ok()
}

struct Policy {
    minimum: Option<String>,
    required_maximum: Option<String>,
}

impl Policy {
    fn refusal(&self, target: &str) -> Option<String> {
        let target = Version::parse(target)?;
        if let Some(minimum) = &self.minimum {
            if Version::parse(minimum).is_some_and(|floor| target.order(&floor) == Ordering::Less) {
                return Some(format!("below your minimumVersion setting ({minimum})"));
            }
        }
        if let Some(maximum) = &self.required_maximum {
            if Version::parse(maximum).is_some_and(|ceiling| target.order(&ceiling) == Ordering::Greater) {
                return Some(format!("above your organization's requiredMaximumVersion ({maximum})"));
            }
        }
        None
    }
}

fn max_version_config() -> (Option<String>, bool) {
    let config = config::growthbook_feature("tengu_max_version_config").unwrap_or(Value::Null);
    let maximum = config
        .get("external")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .and_then(Version::parse)
        .map(|version| version.to_string());
    (maximum, config.get("external_force_downgrade") == Some(&Value::Bool(true)))
}

fn canary_version() -> Option<String> {
    let config = config::growthbook_feature("tengu_canary")?;
    Version::parse(config.get("external")?.as_str()?).map(|version| version.to_string())
}

fn newer(a: &str, b: &str) -> bool {
    updater::order(a, b) == Ordering::Greater
}

struct NativePaths {
    versions: PathBuf,
    staging: PathBuf,
    locks: PathBuf,
    executable: PathBuf,
}

impl NativePaths {
    fn resolve() -> Self {
        let home = home();
        let xdg = |name: &str, fallback: &[&str]| {
            crate::runtime_env::var_os(name)
                .map(PathBuf::from)
                .unwrap_or_else(|| fallback.iter().fold(home.clone(), |path, part| path.join(part)))
        };
        NativePaths {
            versions: xdg("XDG_DATA_HOME", &[".local", "share"]).join("claude").join("versions"),
            staging: xdg("XDG_CACHE_HOME", &[".cache"]).join("claude").join("staging"),
            locks: xdg("XDG_STATE_HOME", &[".local", "state"]).join("claude").join("locks"),
            executable: home.join(".local").join("bin").join(crate::updater::LAUNCHER),
        }
    }

    fn prepare(&self, version: &str) -> Result<PathBuf, String> {
        for dir in [&self.versions, &self.staging, &self.locks] {
            std::fs::create_dir_all(dir).map_err(|error| node_error(&error, "mkdir", dir))?;
        }
        if let Some(bin) = self.executable.parent() {
            std::fs::create_dir_all(bin).map_err(|error| node_error(&error, "mkdir", bin))?;
        }
        if !path_safe(version) {
            return Err(format!("Error: Invalid version string \"{version}\": contains path-unsafe characters"));
        }
        let path = self.versions.join(version);
        reserve(&path)?;
        Ok(path)
    }
}

fn path_safe(version: &str) -> bool {
    !version.is_empty()
        && version.bytes().all(|b| b.is_ascii_alphanumeric() || b"._+-".contains(&b))
        && !version.contains("..")
        && version != "."
}

fn reserve(path: &Path) -> Result<(), String> {
    match std::fs::OpenOptions::new().write(true).create_new(true).open(path) {
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            if std::fs::metadata(path).is_ok_and(|meta| meta.len() == 0) {
                if let Ok(file) = std::fs::File::options().write(true).open(path) {
                    let now = std::time::SystemTime::now();
                    let _ = file.set_times(std::fs::FileTimes::new().set_accessed(now).set_modified(now));
                }
            }
        }
        Err(error) => return Err(node_error(&error, "open", path)),
    }
    Ok(())
}

fn node_error(error: &std::io::Error, syscall: &str, path: &Path) -> String {
    let (code, text) = match crate::platform::errno(&error) {
        Some(libc::EACCES) => ("EACCES", "permission denied"),
        Some(libc::EPERM) => ("EPERM", "operation not permitted"),
        Some(libc::ENOTDIR) => ("ENOTDIR", "not a directory"),
        Some(libc::EROFS) => ("EROFS", "read-only file system"),
        Some(libc::ENOSPC) => ("ENOSPC", "no space left on device"),
        Some(libc::EEXIST) => ("EEXIST", "file already exists"),
        _ => return format!("Error: {error}"),
    };
    format!("Error: {code}: {text}, {syscall} '{}'", path.display())
}

const WSL_WINDOWS_NPM: &str = "\nError: Windows npm found in WSL\n\nYou're running MikMik in WSL but using the Windows npm installation from /mnt/c/, which can't be updated.\n\nTo fix this:\n  1. Install Node.js within your Linux distribution: e.g. sudo apt install nodejs npm\n  2. Make sure Linux npm is in your PATH before the Windows version\n  3. Try updating again with 'mikmik update'\n\n";

fn windows_npm_in_wsl(interop: bool, npm: Option<&str>) -> bool {
    interop && npm.is_some_and(|path| path.starts_with("/mnt/c/"))
}

fn npm_from_windows_path() -> bool {
    let interop = Path::new("/proc/sys/fs/binfmt_misc/WSLInterop").exists();
    if !interop {
        return false;
    }
    let path = crate::runtime_env::var("PATH").unwrap_or_default();
    let npm = std::env::split_paths(&path).map(|dir| dir.join("npm")).find(|candidate| updater::executable(candidate));
    windows_npm_in_wsl(interop, npm.as_deref().and_then(Path::to_str))
}

fn not_installed(target: &str) -> String {
    format!("This build does not replace itself with Claude Code release binaries, so {target} was not installed.")
}

fn current_release_platform() -> Option<&'static str> {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("macos", "aarch64") => Some("darwin-arm64"),
        ("macos", "x86_64") => Some("darwin-x64"),
        ("linux", "x86_64") => Some(if cfg!(target_env = "musl") { "linux-x64-musl" } else { "linux-x64" }),
        ("linux", "aarch64") => Some(if cfg!(target_env = "musl") { "linux-arm64-musl" } else { "linux-arm64" }),
        ("windows", "x86_64") => Some("win32-x64"),
        ("windows", "aarch64") => Some("win32-arm64"),
        _ => None,
    }
}

async fn write_verified(
    file: &mut tokio::fs::File,
    mut response: reqwest::Response,
    expected_size: u64,
    expected_sha256: &str,
) -> anyhow::Result<()> {
    use sha2::{Digest, Sha256};
    use tokio::io::AsyncWriteExt;

    let mut hash = Sha256::new();
    let mut remaining = expected_size;
    while let Some(chunk) = response.chunk().await? {
        remaining = remaining.checked_sub(chunk.len() as u64)
            .ok_or_else(|| anyhow::anyhow!("Update exceeds signed size"))?;
        hash.update(&chunk);
        file.write_all(&chunk).await?;
    }
    if remaining != 0 {
        anyhow::bail!("Incomplete update download");
    }
    if format!("{:x}", hash.finalize()) != expected_sha256 {
        anyhow::bail!("SHA-256 verification failed");
    }
    file.flush().await?;
    Ok(())
}

async fn replace_binary_verified(
    dest: &Path,
    response: reqwest::Response,
    expected_size: u64,
    expected_sha256: &str,
) -> anyhow::Result<()> {
    if response.content_length().is_some_and(|length| length != expected_size) {
        anyhow::bail!("Update size differs from the signed manifest");
    }
    let parent = dest.parent().ok_or_else(|| anyhow::anyhow!("Cannot locate update directory"))?;
    let (file, path) = tempfile::Builder::new().prefix(".mikmik-update-").tempfile_in(parent)?.into_parts();
    let mut file = tokio::fs::File::from_std(file);
    write_verified(&mut file, response, expected_size, expected_sha256).await?;
    let file = file.into_std().await;
    #[cfg(unix)]
    crate::platform::set_file_mode(&file, 0o755)?;
    file.sync_all()?;
    drop(file);
    swap_binary(path, dest)
}

#[cfg(windows)]
fn swap_binary(staged: tempfile::TempPath, dest: &Path) -> anyhow::Result<()> {
    // A mapped executable cannot be overwritten. Keep the old image if rollback fails.
    let backup = dest.with_file_name(format!(".mikmik-old-{}.exe", uuid::Uuid::new_v4()));
    std::fs::rename(dest, &backup)?;
    if let Err(error) = staged.persist(dest) {
        std::fs::rename(&backup, dest).map_err(|rollback| {
            anyhow::anyhow!("Update failed ({error}); restore {} manually: {rollback}", backup.display())
        })?;
        return Err(error.error.into());
    }
    let _ = std::fs::remove_file(backup);
    Ok(())
}

#[cfg(not(windows))]
fn swap_binary(staged: tempfile::TempPath, dest: &Path) -> anyhow::Result<()> {
    staged.persist(dest).map_err(|error| error.error)?;
    Ok(())
}

fn update_asset<'a>(manifest: &'a crate::release_verify::Manifest, platform: &str) -> Result<(u64, &'a str), String> {
    const MAX_BINARY_BYTES: u64 = 512 * 1024 * 1024;
    let entry = manifest.platforms.get(platform).ok_or_else(|| format!("No update for {platform}"))?;
    let binary = if platform.starts_with("win32") { "mikmik.exe" } else { "mikmik" };
    if entry.binary.as_deref() != Some(binary) || !lowercase_sha256(&entry.checksum) {
        return Err(format!("Invalid update entry for {platform}"));
    }
    let size = entry.size.filter(|size| size.fract() == 0.0 && *size >= 1.0 && *size <= MAX_BINARY_BYTES as f64);
    Ok((size.ok_or_else(|| format!("Invalid update size for {platform}"))? as u64, &entry.checksum))
}

fn lowercase_sha256(text: &str) -> bool {
    text.len() == 64 && text.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

async fn download_asset(base: &str, version: &str, platform: &str) -> Result<reqwest::Response, String> {
    let Some(client) = updater::client(std::time::Duration::from_secs(180)) else {
        return Err("HTTP client unavailable".to_string());
    };
    let url = crate::release_verify::github_asset_url(base, version, platform);
    let response = client
        .get(&url)
        .header("user-agent", format!("mikmik-code/{VERSION}"))
        .send()
        .await
        .map_err(|e| format!("Failed to download {url}: {e}"))?;
    if !response.status().is_success() {
        return Err(format!("Failed to download {url}: HTTP {}", response.status()));
    }
    Ok(response)
}

fn release_platform() -> Result<&'static str, String> {
    current_release_platform().ok_or_else(|| {
        format!("Unsupported platform for self-update: {}-{}", std::env::consts::OS, std::env::consts::ARCH)
    })
}

async fn install_from_github_release(base: &str, target: &str) -> Result<(), String> {
    let platform = release_platform()?;
    let release = crate::release_verify::verify_from(
        base, target, crate::release_verify::SignaturePolicy::RequireAlwaysEnforcingRelease,
    ).await.map_err(|error| error.message)?;
    let (size, checksum) = update_asset(&release.manifest, platform)?;
    let asset_resp = download_asset(base, target, platform).await?;
    let current = std::env::current_exe().map_err(|e| format!("Cannot locate running executable: {e}"))?;
    let dest = crate::platform::canonicalize(&current).map_err(|error| error.to_string())?;
    replace_binary_verified(&dest, asset_resp, size, checksum).await.map_err(|error| error.to_string())
}

fn prefer_canary(target: String, ceiling: Option<&str>) -> String {
    match canary_version() {
        Some(canary) if newer(&canary, &target) && !ceiling.is_some_and(|ceiling| newer(&canary, ceiling)) => canary,
        _ => target,
    }
}

fn under_ceiling(target: String, ceiling: Option<&str>) -> Option<String> {
    match ceiling {
        Some(ceiling) if newer(&target, ceiling) => newer(ceiling, VERSION).then(|| ceiling.to_string()),
        _ => Some(target),
    }
}

/// The version an update of `channel` installs, or `None` when a version limit
/// keeps the running one.
async fn update_target(channel: &str, policy: &Policy) -> Result<Option<String>, String> {
    let pointer = !updater::literal_version(channel);
    let (maximum, force) = max_version_config();
    let ceiling = maximum.as_deref();
    let forced = ceiling.filter(|ceiling| force && pointer && newer(VERSION, ceiling));
    let mut target = match forced {
        Some(ceiling) => ceiling.to_string(),
        None => updater::channel_version(channel).await?,
    };
    if !updater::well_formed(&target) {
        return Err(format!(
            "TelemetrySafeError: Invalid version string from {}: not a well-formed version ({} characters)",
            if pointer { "version pointer" } else { "argument" },
            target.encode_utf16().count()
        ));
    }
    if channel == "latest" && forced.is_none() {
        target = prefer_canary(target, ceiling);
    }
    // A forced target is the ceiling itself, so the limit leaves it as it is.
    let target = under_ceiling(target, ceiling);
    Ok(target.filter(|target| policy.refusal(target).is_none()))
}

fn github_releases_base() -> Option<String> {
    crate::release_verify::releases_base().ok().filter(|base| updater::github_repo_from_releases_base(base).is_some())
}

async fn install_latest(channel: &str, policy: &Policy) -> Result<Option<String>, String> {
    let Some(target) = update_target(channel, policy).await? else {
        return Ok(None);
    };
    if let Some(base) = github_releases_base() {
        if !updater::newer_release(&target, VERSION) {
            return Ok(None);
        }
        install_from_github_release(&base, &target).await?;
        return Ok(Some(target));
    }
    let paths = NativePaths::resolve();
    let install = paths.prepare(&target)?;
    if target == VERSION && runnable(&install) && runnable(&paths.executable) {
        return Ok(None);
    }
    Err(not_installed(&target))
}

async fn channel_refusal(channel: &str, policy: &Policy) -> Option<(String, String)> {
    if policy.minimum.is_none() && policy.required_maximum.is_none() {
        return None;
    }
    let version = updater::channel_version(channel).await.ok()?;
    let reason = policy.refusal(&version)?;
    Some((version, reason))
}

async fn update_announcement(channel: String) -> Option<String> {
    let version = updater::channel_version(&channel).await.ok()?;
    if version == VERSION {
        return None;
    }
    Some(if updater::order(&version, VERSION) == Ordering::Less {
        format!("@{channel} is at {version} (older than {VERSION})\u{2026}\n")
    } else {
        format!("Updating to {version}\u{2026}\n")
    })
}

fn record_native() {
    if recorded_method().as_deref() != Some("native") {
        record_method("native", &[("autoUpdates", Value::Bool(false)), ("autoUpdatesProtectedForNative", Value::Bool(true))]);
    }
}

async fn update_native(channel: String, shown: &str, policy: &Policy, style: &Style) -> i32 {
    if let Some((version, reason)) = channel_refusal(&channel, policy).await {
        out(&format!("{}\n", style.yellow(&warn(&format!("The {shown} channel is at {version}, which is {reason}. Staying on {VERSION}.")))));
        return 0;
    }
    let announce = tokio::spawn(update_announcement(channel.clone()));
    let result = install_latest(&channel, policy).await;
    if let Ok(Some(line)) = announce.await {
        out(&line);
    }
    match result {
        Ok(installed) => {
            record_native();
            let done = match installed {
                Some(installed) => format!("MikMik updated to {installed} (was {VERSION})"),
                None => format!("MikMik is up to date ({VERSION})"),
            };
            out(&format!("{}\n", style.green(&crate::cli_mark(crate::CliGlyph::Tick, &done))));
            0
        }
        Err(message) => {
            err(&format!("{}{message}\nTry running \"mikmik doctor\" for diagnostics\n", fail("Failed to install native update\n", "Error: ")));
            1
        }
    }
}

fn npm_view(channel: &str) -> Option<String> {
    let tag = if channel == "stable" { "stable" } else { "latest" };
    let spec = format!("{PACKAGE}@{tag}");
    let (code, stdout) = run_with_timeout("npm", &["view", spec.as_str(), "version", "--prefer-online"], Some(home().as_path()), NPM_VIEW_TIMEOUT)?;
    let version = stdout.trim().to_string();
    let valid = Version::parse(&version).is_some();
    if code != 0 {
        return (!version.is_empty() && valid).then_some(version);
    }
    if !version.is_empty() && !valid {
        return None;
    }
    (!version.is_empty()).then_some(version)
}

async fn cask_version(client: &reqwest::Client, cask: &str) -> Option<String> {
    let response = updater::get(client, &format!("https://formulae.brew.sh/api/cask/{cask}.json")).send().await.ok()?;
    if !response.status().is_success() {
        return None;
    }
    let body: Value = serde_json::from_slice(&crate::util::bounded_body(response, 1_048_576).await.ok()?).ok()?;
    let version = body.get("version")?.as_str()?.trim().to_string();
    Version::parse(&version).is_some().then_some(version)
}

async fn pointer_version(client: &reqwest::Client, channel: &str) -> Option<String> {
    let base = updater::configured_releases_base()?;
    let url = format!("{base}/{channel}");
    for attempt in 1..=3u32 {
        if let Ok(response) = updater::get(client, &url).send().await {
            if response.status().is_success() {
                let body = crate::util::bounded_body(response, 4096).await.ok()?;
                let version = std::str::from_utf8(&body).ok()?.trim().to_string();
                return Version::parse(&version).is_some().then_some(version);
            }
        }
        if attempt < 3 {
            tokio::time::sleep(std::time::Duration::from_millis(500 * 3u64.pow(attempt - 1))).await;
        }
    }
    None
}

pub(crate) async fn homebrew_version(cask: &str, channel: &str) -> Option<String> {
    if config::essential_traffic_only() {
        return None;
    }
    let client = updater::client(HOMEBREW_TIMEOUT)?;
    let (formula, pointer) = tokio::join!(cask_version(&client, cask), pointer_version(&client, channel));
    formula.or(pointer)
}

async fn update_package_manager(exe: &str, channel: &str, style: &Style) -> i32 {
    let manager = package_manager(exe);
    out("\n");
    let report = |command: &str, latest: Option<String>, unknown: &str| {
        match latest {
            None => {
                out(&format!("{}To update manually, run:\n", warn(&format!("{unknown}\n"))));
                out(&format!("{}\n", style.bold(&format!("  {command}"))));
            }
            Some(latest) if updater::order(VERSION, &latest) == Ordering::Less => {
                out(&format!("Update available: {VERSION} \u{2192} {latest}\n\nTo update, run:\n"));
                out(&format!("{}\n", style.bold(&format!("  {command}"))));
            }
            Some(_) => out("MikMik is up to date!\n"),
        }
    };
    match manager {
        Some("homebrew") => {
            out("MikMik is managed by Homebrew.\n");
            let cask = homebrew_cask(exe);
            let name = cask.clone().unwrap_or_else(|| "claude-code".into());
            let latest = homebrew_version(&name, channel).await;
            report(&format!("brew upgrade {name}"), latest, "Couldn't check for updates (network check skipped or unavailable).");
            if cask.as_deref() != Some("claude-code@latest") {
                out("\n");
                out(&style.dim("Tip: For more frequent updates, use the claude-code@latest cask:\n"));
                out(&format!("{}\n", style.dim(&format!("  brew uninstall --cask {name} && brew install --cask claude-code@latest"))));
            }
        }
        Some("apk") => {
            out("MikMik is managed by apk.\n");
            report("apk upgrade claude-code", npm_view(channel), "Couldn't check for updates (no usable answer from npm).");
        }
        Some("winget") => {
            out("MikMik is managed by winget.\n");
            report("winget upgrade Anthropic.ClaudeCode", npm_view(channel), "Couldn't check for updates (no usable answer from npm).");
        }
        _ => out("MikMik is managed by a package manager.\nUse your package manager to update.\n"),
    }
    0
}

fn report_unreachable_registry(style: &Style) {
    err(&format!("{}\n", style.red(&fail("Couldn't check for updates", ""))));
    err(concat!(
        "Couldn't get the latest version from the npm registry\n",
        "\n",
        "Possible causes:\n",
        "  \u{2022} Network problems\n",
        "  \u{2022} npm registry is unreachable\n",
        "  \u{2022} Corporate proxy/firewall blocking npm\n",
        "\n",
        "Try:\n",
        "  \u{2022} Check your internet connection\n",
        "  \u{2022} Run with --debug for details\n",
    ));
    err(&format!("  \u{2022} Manually check: npm view {PACKAGE} version\n  \u{2022} Check if you need to log in: npm whoami\n"));
}

/// The version an npm update installs, and whether a server-side policy forces
/// a downgrade to it.
fn npm_target(latest: &str) -> (String, bool) {
    let (maximum, force) = max_version_config();
    match maximum {
        Some(ceiling) if force && newer(VERSION, &ceiling) => (ceiling, true),
        ceiling => (under_ceiling(latest.to_string(), ceiling.as_deref()).unwrap_or_else(|| VERSION.to_string()), false),
    }
}

fn attempt_npm_update(kind: InstallType) {
    if !crate::lockfile::update_lock() {
        crate::skills::debug_log_line("Another process is currently installing an update");
        return;
    }
    if kind == InstallType::NpmGlobal && npm_from_windows_path() {
        crate::skills::debug_log_line("Windows NPM detected in WSL environment");
        err(WSL_WINDOWS_NPM);
    }
    crate::lockfile::update_unlock();
}

fn update_npm(kind: InstallType, channel: &str, shown: &str, policy: &Policy, style: &Style) -> i32 {
    let Some(latest) = npm_view(channel) else {
        report_unreachable_registry(style);
        return 1;
    };
    let (target, forced) = npm_target(&latest);
    if let Some(reason) = policy.refusal(&target) {
        let lead = if target == latest {
            format!("The {shown} channel is at {target}")
        } else {
            format!("The update target is capped at {target} by a server-side version policy")
        };
        out(&format!("{}\n", style.yellow(&warn(&format!("{lead}, which is {reason}. Staying on {VERSION}.")))));
        return 0;
    }
    if target == VERSION {
        out(&format!("{}\n", style.green(&crate::cli_mark(crate::CliGlyph::Tick, &format!("MikMik is up to date ({VERSION})")))));
        return 0;
    }
    if !forced && updater::order(&target, VERSION) == Ordering::Less {
        out(&format!("{}\n", style.yellow(&format!("You're running {VERSION}, which is newer than the {shown} channel's {target}. Skipping update. To switch back to the channel version, run mikmik install {target}."))));
        return 0;
    }
    if forced {
        out(&format!("{}\n", style.yellow(&format!("Downgrading to {target} (current: {VERSION}) \u{2014} required by a server-side version policy."))));
    } else {
        out(&format!("New version available: {target} (current: {VERSION})\n"));
    }
    out("Installing update\u{2026}\n");
    let (scope, path) = match kind {
        InstallType::NpmLocal => ("local", updater::InstallPath::NpmLocal),
        _ => ("global", updater::InstallPath::NpmGlobal),
    };
    out(&format!("Updating the {scope} installation\u{2026}\n"));
    attempt_npm_update(kind);
    updater::record_result(path, updater::UpdateStatus::InstallFailed, Some(&target));
    err(&format!("{}{}\n", fail("Couldn't install the update\n", "Error: "), not_installed(&target)));
    1
}

fn update_channel(exe: &str, loaded: &config::LoadedSettings) -> String {
    match homebrew_cask(exe) {
        Some(cask) if cask == "claude-code@latest" => "latest".to_string(),
        Some(_) => "stable".to_string(),
        None if homebrew(exe) => "stable".to_string(),
        None => string_setting(loaded, "autoUpdatesChannel").unwrap_or_else(|| "latest".into()),
    }
}

fn report_diagnosis(diagnosis: &Diagnosis, style: &Style) {
    if diagnosis.multiple.len() > 1 {
        out("\n");
        out(&format!("{}\n", style.yellow(&crate::cli_mark_or(crate::CliGlyph::Warning, "Multiple installations found", "Warning: "))));
        for install in &diagnosis.multiple {
            let running = if install.kind == diagnosis.kind.name() { " (currently running)" } else { "" };
            out(&format!("- {} at {}{running}\n", install.kind, install.path));
        }
    }
    if !diagnosis.warnings.is_empty() {
        out("\n");
        for warning in &diagnosis.warnings {
            out(&style.yellow(&crate::cli_mark_or(crate::CliGlyph::Warning, &format!("{}\n", warning.issue), "Warning: ")));
            out(&style.bold(&format!("Fix: {}\n", warning.fix.replace('`', ""))));
        }
    }
}

fn save_first_method(kind: InstallType) {
    out("\nSaving the installation method\u{2026}\n");
    let recorded = kind.method();
    if record_method(recorded, &[]) {
        out(&format!("Installation method set to: {recorded}\n"));
    }
}

fn correct_method(diagnosis: &Diagnosis, style: &Style) {
    let running = diagnosis.kind.name();
    let expected = diagnosis.kind.method();
    let configured = diagnosis.config_install_method.as_str();
    if expected == configured || configured == "unknown" {
        return;
    }
    out("\n");
    out(&format!("{}\n", style.yellow(&crate::cli_mark_or(crate::CliGlyph::Warning, "Config doesn't match this installation", "Warning: "))));
    out(&format!("Config expects: {configured} installation\n"));
    out(&format!("Currently running: {running}\n"));
    out(&format!("{}\n", style.yellow(&format!("Updating the {running} installation you're using"))));
    if record_method(expected, &[]) {
        out(&format!("Installation method set to: {expected}\n"));
    }
}

pub async fn run(settings: Option<&str>, sources: Option<&str>, bare: bool) -> i32 {
    let cwd = std::env::current_dir().unwrap_or_else(|_| home());
    let loaded = config::load_settings(&cwd, settings, sources, bare);
    let policy = policy_from(&loaded);
    let style = Style(crate::daemon_client::claude_color_level(std::io::stdout().is_terminal()) > 0);
    let exe = exec_path();

    out(&format!("Current version: {VERSION}\n"));
    if let Some(repair) = updater::npm_repair(Path::new(&exe), false) {
        err(&format!("{repair}\n"));
        return 1;
    }
    let channel = update_channel(&exe, &loaded);
    let shown = if channel == "rc" { "slow".to_string() } else { channel.clone() };
    out(&format!("Checking for updates to {shown} version\u{2026}\n"));

    let method = recorded_method();
    let diagnosis = diagnose(&exe, method.as_deref(), false);
    report_diagnosis(&diagnosis, &style);
    if diagnosis.kind == InstallType::PackageManager {
        return update_package_manager(&exe, &channel, &style).await;
    }
    if method.is_none() {
        save_first_method(diagnosis.kind);
    } else {
        correct_method(&diagnosis, &style);
    }
    if diagnosis.kind == InstallType::Native {
        return update_native(channel, &shown, &policy, &style).await;
    }
    update_npm(diagnosis.kind, &channel, &shown, &policy, &style)
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    #[test]
    fn an_installation_probe_drains_both_pipes_and_times_out() {
        let run = run_with_timeout("/bin/sh", &["-c", "head -c 262144 /dev/zero >&2; echo prefix"], None, NPM_VIEW_TIMEOUT);
        assert_eq!(run, Some((0, "prefix".into())));
        assert_eq!(run_with_timeout("/bin/sleep", &["10"], None, std::time::Duration::from_millis(100)), None);
    }

    #[test]
    fn a_windows_npm_is_only_refused_under_wsl_interop() {
        assert!(windows_npm_in_wsl(true, Some("/mnt/c/Program Files/nodejs/npm")));
        assert!(!windows_npm_in_wsl(true, Some("/usr/bin/npm")));
        assert!(!windows_npm_in_wsl(true, Some("/mnt/d/nodejs/npm")), "only the c drive counts, as in the reference");
        assert!(!windows_npm_in_wsl(false, Some("/mnt/c/nodejs/npm")));
        assert!(!windows_npm_in_wsl(true, None));
        assert!(WSL_WINDOWS_NPM.starts_with("\nError: Windows npm found in WSL\n\nYou're running MikMik in WSL"));
        assert!(WSL_WINDOWS_NPM.ends_with("3. Try updating again with 'mikmik update'\n\n"));
    }

    use super::*;

    #[tokio::test]
    async fn native_updates_never_install_an_equal_or_older_release() {
        let policy = Policy { minimum: None, required_maximum: None };
        for version in [VERSION, crate::config::VERSION, "1.0.0", &format!("{}-rc.1", crate::config::VERSION)] {
            assert_eq!(install_latest(version, &policy).await.unwrap(), None);
        }
    }

    #[tokio::test]
    async fn github_release_binary_replace_verifies_sha256_before_swapping() {
        use sha2::Digest;
        let dir = std::env::temp_dir().join(format!("mikmik-update-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let dest = dir.join("mikmik");
        std::fs::write(&dest, b"old-binary").unwrap();

        let payload = b"new-mikmik-binary-bytes";
        let good_hash: String = sha2::Sha256::digest(payload).iter().map(|b| format!("{b:02x}")).collect();
        let bad_hash = "0".repeat(64);

        let response = || reqwest::Response::from(http::Response::new(payload.to_vec()));
        let size = payload.len() as u64;
        let err = replace_binary_verified(&dest, response(), size, &bad_hash).await.unwrap_err();
        assert!(err.to_string().contains("SHA-256 verification failed"), "{err}");
        for wrong in [size - 1, size + 1] {
            assert!(replace_binary_verified(&dest, response(), wrong, &good_hash).await.is_err());
        }
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        assert_eq!(std::fs::read(&dest).unwrap(), b"old-binary");

        replace_binary_verified(&dest, response(), size, &good_hash).await.unwrap();
        assert_eq!(std::fs::read(&dest).unwrap(), payload);
        assert!(current_release_platform().is_some());
        assert_eq!(
            crate::release_verify::github_asset_url("https://github.com/KilimcininKorOglu/MikMik/releases", "2.1.347", "darwin-arm64"),
            "https://github.com/KilimcininKorOglu/MikMik/releases/download/v2.1.347/mikmik-darwin-arm64"
        );
        assert_eq!(
            crate::release_verify::github_asset_url("https://github.com/KilimcininKorOglu/MikMik/releases", "2.1.347", "win32-x64"),
            "https://github.com/KilimcininKorOglu/MikMik/releases/download/v2.1.347/mikmik-win32-x64.exe"
        );
        let manifest = serde_json::json!({
            "version": "2.1.347",
            "platforms": {
                "darwin-arm64": { "checksum": good_hash, "size": size, "binary": "mikmik" },
                "win32-x64": { "checksum": good_hash, "size": size, "binary": "mikmik.exe" }
            }
        });
        let mut parsed = crate::release_verify::parse_manifest(&manifest.to_string().into_bytes()).unwrap();
        assert_eq!(update_asset(&parsed, "darwin-arm64").unwrap(), (size, good_hash.as_str()));
        assert_eq!(update_asset(&parsed, "win32-x64").unwrap(), (size, good_hash.as_str()));
        parsed.platforms.get_mut("win32-x64").unwrap().binary = Some("mikmik".into());
        assert!(update_asset(&parsed, "win32-x64").is_err());
        assert!(update_asset(&parsed, "linux-x64").is_err());
        for bad in [None, Some(0.0), Some(1.5), Some(536_870_913.0)] {
            parsed.platforms.get_mut("darwin-arm64").unwrap().size = bad;
            assert!(update_asset(&parsed, "darwin-arm64").is_err());
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn config_mismatch_names_the_running_installation() {
        let local = config_mismatch_issue(InstallType::NpmLocal, Some("global")).expect("local mismatch");
        assert_eq!(local.issue, "Running from local installation but config install method is 'global'");
        assert_eq!(local.fix, "Consider using native installation: `mikmik install`");

        let unset = config_mismatch_issue(InstallType::NpmLocal, None).expect("unset method");
        assert_eq!(unset.issue, "Running from local installation but config install method is 'not set'");

        let native = config_mismatch_issue(InstallType::Native, Some("global")).expect("native mismatch");
        assert_eq!(native.issue, "Running native installation but config install method is 'global'");
        assert_eq!(native.fix, "Run `mikmik install` to update configuration");

        assert!(config_mismatch_issue(InstallType::Native, Some("native")).is_none());
        assert!(config_mismatch_issue(InstallType::NpmLocal, Some("local")).is_none());
        assert!(config_mismatch_issue(InstallType::PackageManager, Some("global")).is_none());
    }

    #[test]
    fn leftover_local_install_warns_only_from_the_global_npm_install() {
        let warning = leftover_local_issue(InstallType::NpmGlobal, true).expect("leftover local");
        assert_eq!(warning.issue, "Local installation exists but not being used");
        assert_eq!(warning.fix, "Consider using native installation: `mikmik install`");
        assert!(leftover_local_issue(InstallType::NpmGlobal, false).is_none());
        assert!(leftover_local_issue(InstallType::NpmLocal, true).is_none());
        assert!(leftover_local_issue(InstallType::Native, true).is_none());
    }

    #[test]
    fn local_alias_issue_is_silent_when_path_or_alias_reaches_it() {
        assert!(local_alias_issue(true, None, false).is_none());
        assert!(local_alias_issue(false, Some("~/.claude/local/claude"), true).is_none());
    }

    #[test]
    fn local_alias_issue_names_the_alias_fix() {
        let missing = local_alias_issue(false, None, false).expect("missing alias");
        assert_eq!(missing.issue, "Local installation not accessible");
        assert_eq!(missing.fix, "Create alias: alias claude=\"~/.claude/local/claude\"");

        let stale = local_alias_issue(false, Some("/opt/bin/claude"), false).expect("stale alias");
        assert_eq!(stale.issue, "Local installation not accessible");
        assert_eq!(
            stale.fix,
            "Alias exists but points to invalid target: /opt/bin/claude. Update alias: alias claude=\"~/.claude/local/claude\""
        );
    }

    #[test]
    fn shell_config_paths_put_zsh_first_and_fish_last() {
        let paths = shell_config_paths();
        assert!(paths.first().is_some_and(|path| path.ends_with(".zshrc")));
        assert!(paths.last().is_some_and(|path| path.ends_with("config.fish")));
        assert!(paths.iter().any(|path| path.ends_with(".bashrc")));
    }

    #[test]
    fn an_unsaved_installation_method_is_not_reported_as_saved() {
        if !crate::runtime_env::alone("cmd_update::tests::an_unsaved_installation_method_is_not_reported_as_saved") {
            return;
        }
        let dir = crate::util::test_kit::scratch("record-method");
        crate::runtime_env::set_var("CLAUDE_CONFIG_DIR", &dir);
        assert!(record_method("native", &[]));
        assert_eq!(recorded_method().as_deref(), Some("native"));

        let file = dir.join("not-a-directory");
        std::fs::write(&file, b"").unwrap();
        crate::runtime_env::set_var("CLAUDE_CONFIG_DIR", file.join("config"));
        assert!(!record_method("native", &[]), "nothing was written");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn the_command_check_names_a_missing_or_unusable_mikmik() {
        let dir = crate::util::test_kit::scratch("command-check");
        let command = dir.join("mikmik");
        let shown = command.display();
        assert_eq!(command_errors(&command), [format!("mikmik command at {shown} missing or broken")]);

        std::fs::write(&command, b"binary").unwrap();
        crate::platform::set_mode(&command, 0o644).unwrap();
        assert_eq!(command_errors(&command), [format!("mikmik command at {shown} missing or broken (not a valid MikMik binary)")]);

        crate::platform::set_mode(&command, 0o755).unwrap();
        assert!(command_errors(&command).is_empty(), "install.sh installs a plain file, not a symlink");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_running_mikmik_is_the_installed_command_in_any_directory() {
        let elsewhere = Path::new("/opt/tools").join(BINARY);
        assert_eq!(installed_command(elsewhere.to_str().unwrap()), elsewhere);
        assert_eq!(installed_command("/work/target/release/claude"), launcher());
    }

    #[cfg(unix)]
    #[test]
    fn a_program_that_the_mikmik_on_the_path_leads_to_is_the_installed_command() {
        if !crate::runtime_env::alone("cmd_update::tests::a_program_that_the_mikmik_on_the_path_leads_to_is_the_installed_command") {
            return;
        }
        // The npm package ships the program as bin/claude.exe and links mikmik to it.
        let root = crate::platform::canonicalize(&crate::util::test_kit::scratch("npm-command")).unwrap();
        let program = root.join("claude.exe");
        std::fs::write(&program, b"binary").unwrap();
        crate::platform::set_mode(&program, 0o755).unwrap();
        let bin = root.join("bin");
        std::fs::create_dir(&bin).unwrap();
        crate::platform::symlink(&program, &bin.join("mikmik")).unwrap();
        crate::runtime_env::set_var("PATH", &bin);

        let command = installed_command(program.to_str().unwrap());
        assert_eq!(command, program);
        assert!(command_errors(&command).is_empty());
        assert!(off_path_issue(&command).is_none());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn the_default_command_is_the_file_of_the_install_scripts_and_not_claude() {
        let expected = if cfg!(windows) { "mikmik\\bin\\mikmik.exe" } else { ".local/bin/mikmik" };
        assert!(launcher().ends_with(expected), "{}", launcher().display());
    }

    #[cfg(unix)]
    #[test]
    fn a_command_outside_the_path_is_reported_with_its_own_directory() {
        if !crate::runtime_env::alone("cmd_update::tests::a_command_outside_the_path_is_reported_with_its_own_directory") {
            return;
        }
        crate::runtime_env::set_var("HOME", "/home/example");
        crate::runtime_env::set_var("PATH", "/usr/bin:/opt/tools/");
        let issue = |command: &str| off_path_issue(Path::new(command)).map(|issue| (issue.issue, issue.fix));
        assert_eq!(issue("/opt/tools/mikmik"), None);
        let (home, home_fix) = issue("/home/example/.local/bin/mikmik").unwrap();
        assert_eq!(home, "Native installation exists but ~/.local/bin is not in your PATH");
        assert!(home_fix.contains("export PATH=\"$HOME/.local/bin:$PATH\""), "{home_fix}");
        let (other, other_fix) = issue("/srv/apps/mikmik").unwrap();
        assert_eq!(other, "Native installation exists but /srv/apps is not in your PATH");
        assert!(other_fix.contains("export PATH=\"/srv/apps:$PATH\""), "{other_fix}");
    }

    #[cfg(unix)]
    #[test]
    fn a_finished_install_leaves_no_advice_to_run_install() {
        if !crate::runtime_env::alone("cmd_update::tests::a_finished_install_leaves_no_advice_to_run_install") {
            return;
        }
        let home = crate::platform::canonicalize(&crate::util::test_kit::scratch("installed-home")).unwrap();
        crate::runtime_env::set_var("HOME", &home);
        let command = home.join(".local/bin/mikmik");
        std::fs::create_dir_all(command.parent().unwrap()).unwrap();
        std::fs::write(&command, b"binary").unwrap();
        crate::platform::set_mode(&command, 0o755).unwrap();

        for exe in [command.to_str().unwrap(), "/work/target/release/claude"] {
            let diagnosis = diagnose(exe, Some("native"), false);
            let advice: Vec<_> = diagnosis.warnings.iter().filter(|warning| warning.fix.contains("mikmik install")).map(|w| &w.issue).collect();
            assert!(advice.is_empty(), "{exe}: {advice:?}");
            assert!(diagnosis.multiple.iter().any(|install| install.kind == "native" && Path::new(&install.path) == command));
        }
        std::fs::remove_dir_all(home).unwrap();
    }
}

pub(crate) async fn install(rest: &[String]) -> i32 {
    use crate::release_verify as verify;
    let target = rest.iter().find(|arg| !arg.starts_with('-')).cloned().unwrap_or_else(|| "latest".to_string());
    out("\nChecking installation\u{2026}\n");
    if updater::installable_target(&target) {
        out(&format!("Installing MikMik native build {target}\u{2026}\n"));
    }
    let failed = |message: &str, force_may_help: bool| {
        let hint = if force_may_help { "\n\nTry running with --force to override checks\n" } else { "" };
        out(&format!("\u{2718} Couldn't install MikMik\n\n{message}\n{hint}"));
        1
    };
    let version = match updater::resolve_target(&target).await {
        Ok(version) => version,
        Err(message) => return failed(&message, true),
    };
    let channel = matches!(target.as_str(), "stable" | "latest");
    let (explicit, require) = if channel { (false, verify::EnforcingRelease::Flag) } else { (true, verify::EnforcingRelease::Not) };
    if channel && verify::channel_release_too_old(&version) {
        return skipped_unverified(&target, &version);
    }
    match verify::verify_release(&version, verify::signature_policy(&version, explicit, require)).await {
        Err(refusal) if channel && refusal.skipped_unverified => skipped_unverified(&target, &version),
        Err(refusal) => failed(&refusal.message, refusal.force_may_help),
        Ok(_) => {
            eprintln!("This build is already a standalone binary; self-install is not implemented.");
            1
        }
    }
}

fn skipped_unverified(target: &str, version: &str) -> i32 {
    let path = config::config_dir().join("settings.json");
    let saved = config::update_settings_file(&path, |settings| {
        settings.insert("autoUpdatesChannel".to_string(), Value::String(target.to_string()));
        Ok(true)
    })
    .is_ok();
    out(&format!("\u{2718} Couldn't install MikMik\n\n{}\n", crate::release_verify::skipped_message(target, version, saved)));
    1
}
