use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const DEFAULT_GIT_TIMEOUT_MS: u64 = 120_000;
const MAX_TIMER_MS: u64 = 2_147_483_647;
const SSH_PROBE_MS: u64 = 5_000;
const CONFIG_READ_MS: u64 = 5_000;

const HOOKS_OFF: [&str; 4] = ["-c", "core.hooksPath=/dev/null", "-c", "core.fsmonitor="];
pub const BATCH_SSH: [&str; 2] = ["-c", "core.sshCommand=ssh -o BatchMode=yes -o StrictHostKeyChecking=yes"];
const PROTOCOLS_OFF: [&str; 10] = [
    "-c", "protocol.ext.allow=never", "-c", "protocol.fd.allow=never", "-c", "protocol.git.allow=never",
    "-c", "protocol.ftp.allow=never", "-c", "protocol.ftps.allow=never",
];
const LAYOUT_PINS: [&str; 4] = ["-c", "init.defaultRefFormat=files", "-c", "core.longpaths=true"];
const REPOSITORY_VARS: [&str; 12] = [
    "GIT_DIR", "GIT_WORK_TREE", "GIT_COMMON_DIR", "GIT_INDEX_FILE", "GIT_CEILING_DIRECTORIES",
    "GIT_DISCOVERY_ACROSS_FILESYSTEM", "GIT_OBJECT_DIRECTORY", "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_SHALLOW_FILE", "GIT_NAMESPACE", "GIT_IMPLICIT_WORK_TREE", "GIT_REFERENCE_BACKEND",
];
const ALIAS_PINS: &str = "'alias.remote-none=version' 'alias.remote-none.command=version' 'alias.remote-/.command=version' 'fetch.bundleURI=' 'help.autocorrect=0'";

const GIT_HOOKS: [&str; 28] = [
    "applypatch-msg", "pre-applypatch", "post-applypatch", "pre-commit", "pre-merge-commit", "prepare-commit-msg", "commit-msg", "post-commit",
    "pre-rebase", "post-checkout", "post-merge", "pre-push", "pre-receive", "update", "proc-receive", "post-receive", "post-update",
    "reference-transaction", "push-to-checkout", "pre-auto-gc", "post-rewrite", "sendemail-validate", "fsmonitor-watchman", "p4-changelist",
    "p4-prepare-changelist", "p4-post-changelist", "p4-pre-submit", "post-index-change",
];
const ALTERNATE_REFS_COMMAND: &str = "f() { git --git-dir=\"$1\" for-each-ref --format='%(objectname)'; }; f";

/// The configuration for a git process that must run nothing a repository names.
pub fn git_env_config() -> Vec<(String, String)> {
    let gate = |name: &str| !matches!(crate::config::growthbook_feature(name), Some(serde_json::Value::Bool(false)));
    let null = if crate::terminal_io::platform() == "windows" { "\\\\.\\NUL" } else { "/dev/null" };
    let mut pairs: Vec<(String, String)> = vec![
        ("core.fsmonitor".into(), String::new()),
        ("core.hooksPath".into(), null.into()),
        ("core.askPass".into(), String::new()),
        ("protocol.ext.allow".into(), "never".into()),
    ];
    if gate("tengu_cozy_parasol") {
        pairs.push(("core.alternateRefsCommand".into(), ALTERNATE_REFS_COMMAND.into()));
    }
    pairs.push(("submodule.recurse".into(), "false".into()));
    pairs.push(("log.showSignature".into(), "false".into()));
    pairs.push(("format.pretty".into(), "medium".into()));
    if gate("bot_protected_tengu_hashed_peach") {
        pairs.push(("mailmap.blob".into(), String::new()));
    }
    pairs.push(("gc.auto".into(), "0".into()));
    pairs.push(("maintenance.auto".into(), "false".into()));
    pairs.push(("diff.autoRefreshIndex".into(), "false".into()));
    pairs.extend(GIT_HOOKS.iter().map(|hook| (format!("hook.{hook}.enabled"), "false".to_string())));
    pairs.push(("core.pager".into(), "cat".into()));
    pairs.push(("core.editor".into(), "true".into()));
    pairs.push(("credential.helper".into(), String::new()));
    pairs
}

pub fn git_timeout() -> Duration {
    Duration::from_millis(env_timeout().unwrap_or(DEFAULT_GIT_TIMEOUT_MS))
}

pub fn install_git_timeout() -> Option<Duration> {
    Some(Duration::from_millis(env_timeout().or_else(awaited_fetch_timeout_ms).unwrap_or(DEFAULT_GIT_TIMEOUT_MS)))
}

pub fn awaited_fetch_timeout_ms() -> Option<u64> {
    if !crate::env_registry::env_bool("CLAUDE_CODE_SYNC_PLUGIN_INSTALL") {
        return None;
    }
    crate::env_registry::env_int("CLAUDE_CODE_HOST_FIRST_TURN_PLUGIN_FETCH_TIMEOUT_MS")
        .filter(|ms| *ms > 0)
        .map(|ms| (ms as u64).min(MAX_TIMER_MS))
}

fn env_timeout() -> Option<u64> {
    crate::env_registry::env_int("CLAUDE_CODE_PLUGIN_GIT_TIMEOUT_MS").filter(|ms| *ms > 0).map(|ms| (ms as u64).min(MAX_TIMER_MS))
}

pub fn seconds(timeout: Duration) -> u64 {
    (timeout.as_millis() as u64 + 500) / 1000
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SshSettings {
    pub command: Option<String>,
    pub variant: Option<String>,
}

fn env_var(name: &str) -> Option<String> {
    crate::runtime_env::var(name).ok()
}

fn non_blank(value: Option<String>) -> Option<String> {
    value.filter(|value| !value.trim().is_empty())
}

fn temp_base() -> PathBuf {
    env_var("CLAUDE_CODE_TMPDIR").filter(|dir| !dir.is_empty()).map(PathBuf::from).unwrap_or_else(|| PathBuf::from("/tmp"))
}

fn make_temp(base: &Path, prefix: &str) -> Option<PathBuf> {
    use crate::platform::DirBuilderExt;
    for _ in 0..16 {
        let suffix: String = uuid::Uuid::new_v4().simple().to_string().chars().take(6).collect();
        let path = base.join(format!("{prefix}{suffix}"));
        match std::fs::DirBuilder::new().mode(0o700).create(&path) {
            Ok(()) => return Some(path),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(_) => return None,
        }
    }
    None
}

fn shell_words(args: &[&str]) -> String {
    args.iter().map(|arg| {
        if arg.is_empty() {
            "''".to_string()
        } else if arg.chars().all(|c| c.is_ascii_alphanumeric() || "_./:=@+,-".contains(c)) {
            arg.to_string()
        } else {
            format!("'{}'", arg.replace('\'', "'\"'\"'"))
        }
    }).collect::<Vec<_>>().join(" ")
}

fn config_pins() -> BTreeMap<String, String> {
    let mut pins = BTreeMap::new();
    for name in ["GIT_CONFIG_GLOBAL", "GIT_CONFIG_SYSTEM"] {
        if let Some(value) = env_var(name) {
            pins.insert(name.to_string(), value);
        }
    }
    let Some(count) = env_var("GIT_CONFIG_COUNT") else { return pins };
    let Some(number) = count.parse::<i64>().ok().filter(|n| *n > 0) else { return pins };
    pins.insert("GIT_CONFIG_COUNT".into(), count);
    for index in 0..number {
        let Some(key) = env_var(&format!("GIT_CONFIG_KEY_{index}")) else { break };
        pins.insert(format!("GIT_CONFIG_KEY_{index}"), key);
        if let Some(value) = env_var(&format!("GIT_CONFIG_VALUE_{index}")) {
            pins.insert(format!("GIT_CONFIG_VALUE_{index}"), value);
        }
    }
    pins
}

pub fn absolute_path(path: &str) -> String {
    let kept: Vec<&str> = path.split(':').filter(|entry| entry.starts_with('/')).collect();
    if kept.is_empty() { "/dev/null".into() } else { kept.join(":") }
}

#[derive(Clone, Debug, Default)]
pub struct EnvChanges(pub BTreeMap<String, Option<String>>);

impl EnvChanges {
    fn set(&mut self, name: &str, value: impl Into<String>) {
        self.0.insert(name.to_string(), Some(value.into()));
    }

    fn remove(&mut self, name: &str) {
        self.0.insert(name.to_string(), None);
    }

    pub(crate) fn get(&self, name: &str) -> Option<String> {
        match self.0.get(name) {
            Some(value) => value.clone(),
            None => env_var(name),
        }
    }

    pub(crate) fn apply(&self, command: &mut Command) {
        for (name, value) in &self.0 {
            match value {
                Some(value) => { command.env(name, value); }
                None => { command.env_remove(name); }
            }
        }
    }
}

fn config_command(dir: &Path, ceiling: &Path) -> Command {
    let mut env = EnvChanges::default();
    for (name, _) in crate::runtime_env::vars() {
        let upper = name.to_ascii_uppercase();
        let config_entry = upper.starts_with("GIT_CONFIG_KEY_") || upper.starts_with("GIT_CONFIG_VALUE_");
        if REPOSITORY_VARS.contains(&upper.as_str()) || ["GIT_CONFIG_COUNT", "GIT_CONFIG_PARAMETERS", "GIT_CONFIG_GLOBAL", "GIT_CONFIG_SYSTEM", "GIT_CONFIG"].contains(&upper.as_str()) || config_entry {
            env.remove(&name);
        }
    }
    for (name, value) in config_pins() {
        env.set(&name, value);
    }
    env.set("GIT_CEILING_DIRECTORIES", ceiling.display().to_string());
    for (name, value) in [
        ("GIT_ALLOW_PROTOCOL", "/"), ("GIT_CONFIG_PARAMETERS", ALIAS_PINS), ("GIT_NO_LAZY_FETCH", "1"),
        ("GIT_NO_REPLACE_OBJECTS", "1"), ("GIT_TERMINAL_PROMPT", "0"), ("GIT_LFS_SKIP_SMUDGE", "1"),
        ("LC_ALL", "C"), ("LANGUAGE", "C"), ("GIT_SSH_COMMAND", "false"),
    ] {
        env.set(name, value);
    }
    if let Some(path) = env.get("PATH") {
        env.set("PATH", absolute_path(&path));
    }
    let mut command = crate::platform::command("git");
    command.args(HOOKS_OFF).current_dir(dir);
    env.apply(&mut command);
    command
}

fn run_config(command: &mut Command) -> Option<Run> {
    crate::sandbox::helper_env::launch(command);
    run_with_timeout(command, Some(Duration::from_millis(CONFIG_READ_MS))).ok()
}

fn read_user_config(dir: &Path, pattern: &str, ceiling: &Path) -> Option<Vec<(String, String)>> {
    let mut command = config_command(dir, ceiling);
    command.args(["config", "--includes", "--null", "--show-scope", "--get-regexp", pattern]);
    let run = run_config(&mut command)?;
    if !run.output.status.success() {
        let code = run.output.status.code();
        return (matches!(code, Some(1 | 129)) && !run.timed_out).then(Vec::new);
    }
    let stdout = String::from_utf8_lossy(&run.output.stdout);
    let fields: Vec<&str> = stdout.split('\0').collect();
    let mut pairs = Vec::new();
    let mut index = 0;
    while index + 1 < fields.len() {
        let (scope, entry) = (fields[index], fields[index + 1]);
        if matches!(scope, "system" | "global" | "command") {
            if let Some((key, value)) = entry.split_once('\n') {
                pairs.push((key.to_string(), value.to_string()));
            }
        }
        index += 2;
    }
    Some(pairs)
}

fn first_word(command: &str) -> String {
    let trimmed = command.trim();
    let mut chars = trimmed.chars();
    match chars.next() {
        Some(quote @ ('"' | '\'')) => chars.as_str().split(quote).next().unwrap_or("").to_string(),
        Some(_) => trimmed.split_whitespace().next().unwrap_or("").to_string(),
        None => String::new(),
    }
}

fn program_name(program: &str) -> String {
    let normalized = program.trim().replace('\\', "/");
    let base = normalized.rsplit('/').next().unwrap_or("").to_lowercase();
    base.strip_suffix(".exe").map(str::to_string).unwrap_or(base)
}

enum ShellPiece {
    Break,
    Quote,
    Char(char),
}

/// Reads one piece of a shell command that starts with `c`. An escape with
/// nothing after it gives `None`.
fn shell_piece(c: char, quote: &mut Option<char>, rest: &mut std::str::Chars) -> Option<ShellPiece> {
    match (c, *quote) {
        (' ' | '\t' | '\n' | '\r', None) => Some(ShellPiece::Break),
        ('\'' | '"', None) => {
            *quote = Some(c);
            Some(ShellPiece::Quote)
        }
        (_, Some(open)) if c == open => {
            *quote = None;
            Some(ShellPiece::Quote)
        }
        ('\\', open) if open != Some('\'') => rest.next().map(ShellPiece::Char),
        _ => Some(ShellPiece::Char(c)),
    }
}

fn shell_program(command: &str) -> String {
    let mut word = String::new();
    let mut quote: Option<char> = None;
    let mut first = true;
    let mut chars = command.chars();
    while let Some(c) = chars.next() {
        match shell_piece(c, &mut quote, &mut chars) {
            Some(ShellPiece::Break) => first = false,
            Some(ShellPiece::Char(c)) if first => word.push(c),
            Some(_) => {}
            None => return String::new(),
        }
    }
    if quote.is_some() {
        return String::new();
    }
    word.split('/').rfind(|part| !part.is_empty()).unwrap_or("").to_string()
}

fn chosen_ssh(env: &EnvChanges, command: Option<&str>) -> (String, Option<String>) {
    let explicit = non_blank(env.get("GIT_SSH_COMMAND")).or_else(|| non_blank(command.map(str::to_string)));
    let program = non_blank(env.get("GIT_SSH"));
    match explicit {
        Some(explicit) => { let named = first_word(&explicit); (explicit, Some(named)) }
        None => {
            let ssh = crate::terminal_io::which("ssh").unwrap_or_else(|| "ssh".into());
            (shell_words(&[program.as_deref().unwrap_or(&ssh)]), program)
        }
    }
}

fn ssh_kind(env: &EnvChanges, program: &str) -> &'static str {
    if let Some(variant) = env.get("GIT_SSH_VARIANT").filter(|variant| variant != "auto") {
        return match variant.as_str() {
            "plink" => "plink",
            "putty" | "tortoiseplink" | "simple" => "other",
            _ => "ssh",
        };
    }
    match program_name(program).as_str() {
        "ssh" => "ssh",
        "plink" => "plink",
        _ => "other",
    }
}

fn batch_ssh_command(env: &EnvChanges, command: Option<&str>) -> String {
    let (chosen, named) = chosen_ssh(env, command);
    let kind = named.as_deref().map_or("ssh", |program| ssh_kind(env, program));
    let options = match kind {
        "ssh" => "-o BatchMode=yes -o StrictHostKeyChecking=yes",
        "plink" => "-batch",
        _ => return chosen,
    };
    if options == "-batch" && already_batch(&chosen) {
        return chosen;
    }
    format!("{chosen} {options}")
}

fn already_batch(command: &str) -> bool {
    let trimmed = command.trim();
    let first_len = match trimmed.chars().next() {
        Some(quote @ ('"' | '\'')) => trimmed[1..].find(quote).map_or(trimmed.len(), |end| end + 2),
        _ => trimmed.find(char::is_whitespace).unwrap_or(trimmed.len()),
    };
    trimmed[first_len..].split_whitespace().any(|word| word == "-batch")
}

fn home() -> String {
    crate::platform::home_dir().map(|home| home.display().to_string()).filter(|home| home.starts_with('/')).unwrap_or_else(|| "/".into())
}

pub(super) fn bitbucket_ssh(url: &str) -> bool {
    static HOST: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"(?i)^(?:(?:git\+)?ssh://)?(?:[^@/:]+@)?(?:ssh\.)?bitbucket\.org[:/]").expect("Bitbucket SSH address")
    });
    HOST.is_match(url)
}

pub(super) const BITBUCKET_HINT: &str = "Bitbucket has moved SSH from bitbucket.org to ssh.bitbucket.org. MikMik tried both. If this works in your terminal, use ssh.bitbucket.org in the address: ssh -T git@ssh.bitbucket.org";

fn bitbucket_command(ssh: &str) -> String {
    // Retry transport failures only. A remote command's exit status must
    // not cause it to run again. Keep the caller's strict host checks.
    format!(r#"s() {{
    for a do
        case "$a" in
            *@bitbucket.org|bitbucket.org)
                {ssh} -o ConnectTimeout=5 "$@" && return
                c=$?; [ "$c" = 255 ] || return "$c"
                {ssh} -o ConnectTimeout=10 -o HostName=ssh.bitbucket.org "$@" && return
                c=$?; [ "$c" = 255 ] || return "$c"
                {ssh} -o ConnectTimeout=10 -o HostName=ssh.bitbucket.org -o HostKeyAlias=bitbucket.org "$@"; return $?;;
            *@ssh.bitbucket.org|ssh.bitbucket.org)
                {ssh} "$@" && return
                c=$?; [ "$c" = 255 ] || return "$c"
                {ssh} -o HostKeyAlias=bitbucket.org "$@"; return $?;;
        esac
    done
    {ssh} "$@"
}}; s"#)
}

fn from_folder(dir: &str, command: &str) -> String {
    format!("CDPATH= cd -- {} 2>/dev/null || cd / || exit 1; {command}", shell_words(&[dir]))
}

fn speaks_openssh(command: &str, env: &EnvChanges, cwd: &Path) -> bool {
    let script = format!("{command} \"$@\"");
    let mut probe = crate::platform::command("sh");
    probe.args(["-c", &script, command, "-G", "-o", "SendEnv=GIT_PROTOCOL", "example.invalid"])
        .current_dir(cwd).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    crate::platform::process_group(&mut probe);
    env.apply(&mut probe);
    let Ok(mut child) = probe.spawn() else { return false };
    let deadline = Instant::now() + Duration::from_millis(SSH_PROBE_MS);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return status.code() == Some(0),
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(20)),
            _ => {
                let _ = crate::platform::kill_group(child.id(), crate::platform::SIGKILL);
                let _ = child.wait();
                return false;
            }
        }
    }
}

pub fn ssh_settings(url: &str) -> SshSettings {
    if url.starts_with("file://") {
        return SshSettings::default();
    }
    let base = std::path::absolute(temp_base()).unwrap_or_else(|_| temp_base());
    let dir = if base.display().to_string().contains(':') { None } else { make_temp(&base, "claude-ssh-config-") };
    let Some(dir) = dir else {
        crate::skills::debug_log_at("ERROR", &format!(
            "[plugins] could not read your git ssh settings: no private temporary directory could be made under {} (the path must not contain ':'). Plugin and marketplace clones ignore your core.sshCommand and ssh.variant and use GIT_SSH_COMMAND, GIT_SSH or plain ssh. Set CLAUDE_CODE_TMPDIR to a usable directory to fix this.",
            base.display()
        ));
        return SshSettings::default();
    };
    let settings = read_ssh_settings(&dir, &base);
    let _ = std::fs::remove_dir_all(&dir);
    settings
}

fn read_ssh_settings(dir: &Path, base: &Path) -> SshSettings {
    let Some(pairs) = read_user_config(dir, r"^(core\.sshcommand|ssh\.variant)$", base) else {
        crate::skills::debug_log_at("ERROR", "[plugins] could not read your git ssh settings (git config failed or timed out). Plugin and marketplace clones ignore your core.sshCommand and ssh.variant and use GIT_SSH_COMMAND, GIT_SSH or plain ssh.");
        return SshSettings::default();
    };
    let last = |key: &str| pairs.iter().rev().find(|(name, _)| name == key).map(|(_, value)| value.clone());
    let command = if non_blank(env_var("GIT_SSH_COMMAND")).is_some() { None } else { last("core.sshcommand") };
    let declared = if env_var("GIT_SSH_VARIANT").is_none() { last("ssh.variant") } else { None };
    let mut probe_env = EnvChanges::default();
    if let Some(path) = env_var("PATH") {
        probe_env.set("PATH", absolute_path(&path));
    }
    let variant = match unknown_ssh(command.as_deref(), declared.as_deref()) {
        Some(chosen) if speaks_openssh(&from_folder(&home(), &chosen), &probe_env, dir) => Some("ssh".to_string()),
        _ => declared,
    };
    SshSettings { command, variant }
}

/// The user's ssh command when neither its name nor a declared variant tells
/// which options it takes, so that only a probe can.
fn unknown_ssh(command: Option<&str>, declared: Option<&str>) -> Option<String> {
    let named_variant = |variant: Option<&str>| variant.is_some_and(|variant| variant != "auto");
    if crate::platform::platform() == crate::platform::Platform::Windows || named_variant(declared) || named_variant(env_var("GIT_SSH_VARIANT").as_deref()) {
        return None;
    }
    let (chosen, named) = chosen_ssh(&EnvChanges::default(), command);
    named.filter(|named| !["ssh", "plink", "tortoiseplink"].contains(&program_name(named).as_str())).map(|_| chosen)
}

const TEMPLATE_REFUSAL: &str = "plugin fetch refused: a git template's URL rewrite could not be used or checked";

/// The template folder that git uses for a new repository.
struct Template {
    /// Empty when git uses no template.
    path: PathBuf,
    /// Whether its rules may apply when only root can change the folder.
    trusted: bool,
}

fn config_output(dir: &Path, args: &[&str]) -> Option<std::process::Output> {
    let mut git = config_command(dir, dir.parent()?);
    let run = run_config(git.args(args))?;
    (!run.timed_out).then_some(run.output)
}

/// The folder that `init.templateDir` names. The inner value is `None` when
/// the setting does not exist.
fn configured_template(dir: &Path, ceiling: &Path) -> Option<Option<PathBuf>> {
    let config = config_output(dir, &["config", "--includes", "--path", "--null", "--get", "init.templateDir"])?;
    if config.status.success() {
        let path = std::str::from_utf8(config.stdout.strip_suffix(&[0])?).ok()?;
        return Some(Some(if path.is_empty() { PathBuf::new() } else { ceiling.join(path) }));
    }
    (config.status.code() == Some(1) && config.stderr.is_empty()).then_some(None)
}

fn installed_templates(exec_path: &Path) -> Option<PathBuf> {
    Some(exec_path.parent()?.parent()?.join("share/git-core/templates"))
}

/// The folder that git uses when the user names none. Homebrew git reports it
/// through the link `opt/git`, so this one path may contain a symlink.
fn default_template(exec_path: &Path) -> Option<Template> {
    let path = installed_templates(exec_path)?;
    if !path.is_absolute() || super::network_shaped(path.to_str()?) {
        return None;
    }
    match crate::platform::canonicalize(&path) {
        // Nobody checks who owns a link, so rules found through one never apply.
        Ok(real) => Some(Template { trusted: real == path, path: real }),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Some(Template { path: PathBuf::new(), trusted: false }),
        Err(_) => None,
    }
}

fn find_template(dir: &Path, ceiling: &Path) -> Option<Template> {
    if let Some(path) = crate::runtime_env::var_os("GIT_TEMPLATE_DIR") {
        return Some(Template { path: path.into(), trusted: true });
    }
    if let Some(path) = configured_template(dir, ceiling)? {
        return Some(Template { path, trusted: true });
    }
    let exec = config_output(dir, &["--exec-path"])?;
    if !exec.status.success() {
        return None;
    }
    let exec_path = Path::new(std::str::from_utf8(&exec.stdout).ok()?.trim_end());
    // GIT_EXEC_PATH makes this folder the user's choice too.
    if env_var("GIT_EXEC_PATH").is_some_and(|path| !path.is_empty()) {
        return Some(Template { path: installed_templates(exec_path)?, trusted: true });
    }
    default_template(exec_path)
}

fn template_trusted(meta: &std::fs::Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        // SAFETY: geteuid has no arguments or preconditions.
        unsafe { libc::geteuid() != 0 && meta.uid() == 0 && meta.mode() & 0o022 == 0 }
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
        false
    }
}

fn template_options(dir: &Path, ceiling: &Path, template: &Template, url: &str) -> Option<Vec<(String, String)>> {
    if template.path.as_os_str().is_empty() {
        return Some(Vec::new());
    }
    let path = ceiling.join(&template.path).join("config");
    if !path.is_absolute() || super::network_shaped(path.to_str()?) {
        return None;
    }
    let Some(trusted) = vet_template_config(&path, template.trusted)? else { return Some(Vec::new()) };
    let (bytes, meta) = read_template_config(&path)?;
    template_rules(&template_entries(dir, &bytes)?, url, trusted && template_trusted(&meta))
}

/// Refuses a config file behind a symlink. The inner value tells whether its
/// rules may apply, and is `None` when there is no config file.
fn vet_template_config(path: &Path, mut trusted: bool) -> Option<Option<bool>> {
    let mut part = PathBuf::new();
    for component in path.components() {
        if component == std::path::Component::ParentDir {
            return None;
        }
        part.push(component);
        let meta = match std::fs::symlink_metadata(&part) {
            Ok(meta) if !meta.is_symlink() => meta,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Some(None),
            _ => return None,
        };
        trusted &= template_trusted(&meta);
        if part == path && !meta.is_file() {
            return None;
        }
    }
    Some(Some(trusted))
}

fn read_template_config(path: &Path) -> Option<(Vec<u8>, std::fs::Metadata)> {
    use std::io::Read;
    const LIMIT: u64 = 1024 * 1024;
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = options.open(path).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.len() > LIMIT {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(LIMIT + 1).read_to_end(&mut bytes).ok()?;
    if bytes.len() as u64 > LIMIT || bytes.contains(&0) {
        return None;
    }
    Some((bytes, meta))
}

fn template_entries(dir: &Path, bytes: &[u8]) -> Option<String> {
    // Parse a bounded snapshot, never the live template. Git must not
    // follow includes or install template hooks, filters or other files.
    let snapshot = dir.join("template-config");
    std::fs::write(&snapshot, bytes).ok()?;
    let mut git = config_command(dir, dir.parent()?);
    git.args(["config", "--no-includes", "--null", "--list", "--file"]).arg(snapshot);
    let run = run_config(&mut git)?;
    if run.timed_out || !run.output.status.success() {
        return None;
    }
    String::from_utf8(run.output.stdout).ok()
}

fn usable_rewrite(base: &str, rest: &str) -> bool {
    !base.contains('=') && super::checked_git_url(&format!("{base}{rest}")).is_ok()
}

fn template_rules(entries: &str, url: &str, trusted: bool) -> Option<Vec<(String, String)>> {
    let mut args = Vec::new();
    for entry in entries.split_terminator('\0') {
        let (key, value) = entry.split_once('\n').unwrap_or((entry, ""));
        if key == "include.path" || key.starts_with("includeif.") && key.ends_with(".path") {
            return None;
        }
        if let Some(base) = key.strip_prefix("url.").and_then(|key| key.strip_suffix(".insteadof")) {
            let Some(rest) = url.strip_prefix(value) else { continue };
            if !trusted || !usable_rewrite(base, rest) {
                return None;
            }
        } else if !trusted || !matches!(key, "http.proxy" | "http.sslcainfo" | "http.sslcapath") {
            continue;
        }
        args.push((key.to_owned(), value.to_owned()));
    }
    Some(args)
}

pub(super) fn download_git(ceiling: &Path, url: &str, pinned: bool) -> Result<PluginGit, &'static str> {
    let base = if cfg!(windows) { crate::runtime_env::temp_dir() } else { temp_base() };
    let options = make_temp(&base, "claude-template-").and_then(|dir| {
        let options = find_template(&dir, ceiling).and_then(|template| template_options(&dir, ceiling, &template, url));
        let _ = std::fs::remove_dir_all(dir);
        options
    });
    let args = match options {
        Some(args) => args,
        None if pinned => Vec::new(),
        None => return Err(TEMPLATE_REFUSAL),
    };
    let settings = ssh_settings(url);
    let mut git = plugin_git(ceiling, &settings);
    if bitbucket_ssh(url) && git.env.get("GIT_SSH_VARIANT").as_deref() == Some("ssh") {
        let mut env = EnvChanges::default();
        env.set("GIT_SSH_VARIANT", "ssh");
        let command = bitbucket_command(&batch_ssh_command(&env, settings.command.as_deref()));
        git.env.set("GIT_SSH_COMMAND", from_folder(&home(), &command));
    }
    // Proxy and mirror URLs may contain private information. As for
    // credential.interactive, keep them out of the process argument list.
    if !args.is_empty() {
        let mut count = git.env.get("GIT_CONFIG_COUNT").and_then(|s| s.parse::<usize>().ok()).ok_or(TEMPLATE_REFUSAL)?;
        for (key, value) in args {
            git.env.set(&format!("GIT_CONFIG_KEY_{count}"), key);
            git.env.set(&format!("GIT_CONFIG_VALUE_{count}"), value);
            count += 1;
        }
        git.env.set("GIT_CONFIG_COUNT", count.to_string());
    }
    Ok(git)
}

pub struct PluginGit {
    pub pin_args: Vec<String>,
    pub in_checkout_args: Vec<String>,
    pub env: EnvChanges,
}

pub fn plugin_git(ceiling: &Path, settings: &SshSettings) -> PluginGit {
    let mut env = EnvChanges::default();
    for (name, _) in crate::runtime_env::vars() {
        if REPOSITORY_VARS.contains(&name.to_ascii_uppercase().as_str()) {
            env.remove(&name);
        }
    }
    for (name, value) in [("GIT_TERMINAL_PROMPT", "0"), ("GIT_ASKPASS", ""), ("GCM_INTERACTIVE", "never")] {
        env.set(name, value);
    }
    let count = env_var("GIT_CONFIG_COUNT").and_then(|count| count.parse::<i64>().ok()).filter(|n| *n > 0).unwrap_or(0);
    env.set("GIT_CONFIG_COUNT", (count + 1).to_string());
    env.set(&format!("GIT_CONFIG_KEY_{count}"), "credential.interactive");
    env.set(&format!("GIT_CONFIG_VALUE_{count}"), "false");
    let mut pin_args: Vec<String> = PROTOCOLS_OFF.iter().map(|arg| arg.to_string()).collect();
    if let Some(allowed) = env_var("GIT_ALLOW_PROTOCOL") {
        let allowed: Vec<&str> = allowed.split(':').collect();
        for protocol in ["https", "http", "ssh", "file"].into_iter().filter(|protocol| !allowed.contains(protocol)) {
            pin_args.extend(["-c".to_string(), format!("protocol.{protocol}.allow=never")]);
        }
    }
    pin_args.extend(LAYOUT_PINS.iter().map(|arg| arg.to_string()));
    if env_var("GIT_SSH_VARIANT").is_none_or(|variant| variant == "auto") {
        let variant = match settings.variant.as_deref().filter(|variant| *variant != "auto") {
            Some(variant) => variant.to_string(),
            None => {
                let program = shell_program(&chosen_ssh(&env, settings.command.as_deref()).0).to_lowercase();
                let program = program.strip_suffix(".exe").unwrap_or(&program).to_string();
                if ["ssh", "plink", "tortoiseplink"].contains(&program.as_str()) { program } else { "auto".into() }
            }
        };
        env.set("GIT_SSH_VARIANT", variant);
    }
    env.remove("GIT_ALLOW_PROTOCOL");
    // Propagate the empty template to recursive Git subprocesses too.
    env.set("GIT_TEMPLATE_DIR", "");
    pin_args.extend(["-c".into(), "init.templateDir=".into()]);
    let ssh = from_folder(&home(), &batch_ssh_command(&env, settings.command.as_deref()));
    env.remove("GIT_SSH");
    env.set("GIT_SSH_COMMAND", ssh);
    env.set("GIT_LFS_SKIP_SMUDGE", "1");
    env.set("GIT_DEFAULT_REF_FORMAT", "files");
    if let Some(path) = env.get("PATH") {
        env.set("PATH", absolute_path(&path));
    }
    env.set("GIT_CEILING_DIRECTORIES", ceiling.display().to_string());
    let in_checkout_args = HOOKS_OFF.iter().chain(BATCH_SSH.iter()).map(|arg| arg.to_string()).chain(pin_args.iter().cloned()).collect();
    PluginGit { pin_args, in_checkout_args, env }
}

pub struct Run {
    pub output: std::process::Output,
    pub timed_out: bool,
}

/// Collects a child's pipe on a thread. A transport helper can keep a pipe open
/// after git exits, so the bytes already read stay available to the timeout
/// diagnostic even when EOF never arrives.
struct PipeReader {
    thread: std::thread::JoinHandle<()>,
    bytes: std::sync::Arc<std::sync::Mutex<Vec<u8>>>,
}

impl PipeReader {
    fn start(mut stream: impl std::io::Read + Send + 'static) -> Self {
        let bytes = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let output = bytes.clone();
        let thread = std::thread::spawn(move || {
            let mut buf = [0; 8192];
            loop {
                match stream.read(&mut buf) {
                    Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) | Ok(0) => break,
                    Ok(n) => output.lock().unwrap().extend_from_slice(&buf[..n]),
                }
            }
        });
        Self { thread, bytes }
    }

    fn finish(self, timed_out: bool) -> Vec<u8> {
        if !timed_out {
            let _ = self.thread.join();
        }
        std::mem::take(&mut *self.bytes.lock().unwrap())
    }
}

/// Waits until both pipes reach EOF. Returns false when the deadline comes first.
fn drained(pipes: [&PipeReader; 2], deadline: Instant) -> bool {
    while pipes.iter().any(|pipe| !pipe.thread.is_finished()) {
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    true
}

/// Waits for the child and returns its status and whether the time ran out.
fn wait_until(child: &mut std::process::Child, pipes: [&PipeReader; 2], deadline: Option<Instant>) -> std::io::Result<(std::process::ExitStatus, bool)> {
    loop {
        if let Some(status) = child.try_wait()? {
            // A helper may have inherited the pipes and outlived git.
            // Never signal the process group after reaping its leader.
            return Ok((status, deadline.is_some_and(|deadline| !drained(pipes, deadline))));
        }
        if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
            let _ = crate::platform::kill_group(child.id(), crate::platform::SIGKILL);
            let _ = child.kill();
            return Ok((child.wait()?, true));
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

pub fn run_with_timeout(command: &mut Command, timeout: Option<Duration>) -> std::io::Result<Run> {
    let mut child = crate::platform::process_group(command.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped())).spawn()?;
    let stdout = PipeReader::start(child.stdout.take().expect("piped stdout"));
    let stderr = PipeReader::start(child.stderr.take().expect("piped stderr"));
    let deadline = timeout.map(|timeout| Instant::now() + timeout);
    let (status, timed_out) = wait_until(&mut child, [&stdout, &stderr], deadline)?;
    let output = std::process::Output { status, stdout: stdout.finish(timed_out), stderr: stderr.finish(timed_out) };
    Ok(Run { output, timed_out })
}

pub fn ls_remote(url: &str, flags: &[&str], patterns: &[&str], timeout: Option<Duration>) -> std::io::Result<Run> {
    let root = Path::new("/");
    let temp = if root.join(".git").symlink_metadata().is_err() { None } else {
        Some(make_temp(&temp_base(), "claude-lsremote-").ok_or_else(|| std::io::Error::other("could not make a temporary folder"))?)
    };
    let dir = temp.clone().unwrap_or_else(|| root.to_path_buf());
    let git = match download_git(&dir, url, false) {
        Ok(git) => git,
        Err(error) => {
            if let Some(temp) = temp {
                let _ = std::fs::remove_dir_all(temp);
            }
            return Err(std::io::Error::other(error));
        }
    };
    let mut command = crate::platform::command("git");
    command.arg("-C").arg(&dir).args(&git.in_checkout_args).args(["-c", "safe.bareRepository=explicit", "ls-remote"])
        .args(flags).arg("--").arg(url).args(patterns).current_dir(root);
    git.env.apply(&mut command);
    crate::sandbox::helper_env::launch(&mut command);
    let result = run_with_timeout(&mut command, timeout);
    if let Some(temp) = temp {
        let _ = std::fs::remove_dir_all(temp);
    }
    result
}

#[cfg(all(test, unix))]
#[path = "git_env_tests.rs"]
mod template_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn template_rewrites_only_block_affected_addresses_and_never_import_hooks() {
        let rules = "core.hookspath\n/tmp/hooks\0url.https://mirror.invalid/.insteadof\nhttps://origin.invalid/\0";
        let url = "https://origin.invalid/org/repo";
        assert_eq!(template_rules(rules, url, false), None);
        assert_eq!(template_rules(rules, "https://other.invalid/org/repo", false), Some(Vec::new()));
        assert_eq!(template_rules(rules, url, true).unwrap(), [("url.https://mirror.invalid/.insteadof".to_owned(), "https://origin.invalid/".to_owned())]);
        assert_eq!(template_rules("url.ext::bad.insteadof\nhttps://origin.invalid/\0", url, true), None);
        assert_eq!(template_rules("include.path\nelsewhere\0", url, true), None);
    }

    #[test]
    fn batch_options_follow_the_ssh_kind() {
        let mut env = EnvChanges::default();
        env.remove("GIT_SSH_COMMAND");
        env.remove("GIT_SSH");
        env.set("GIT_SSH_VARIANT", "ssh");
        assert_eq!(batch_ssh_command(&env, Some("ssh -i ~/.ssh/deploy")), "ssh -i ~/.ssh/deploy -o BatchMode=yes -o StrictHostKeyChecking=yes");
        env.remove("GIT_SSH_VARIANT");
        assert_eq!(batch_ssh_command(&env, Some("\"/opt/PuTTY/plink.exe\" -P 22")), "\"/opt/PuTTY/plink.exe\" -P 22 -batch");
        assert_eq!(batch_ssh_command(&env, Some("plink -batch -P 22")), "plink -batch -P 22");
        assert_eq!(batch_ssh_command(&env, Some("my-tunnel --x")), "my-tunnel --x");
        env.set("GIT_SSH_COMMAND", "ssh -v");
        assert_eq!(batch_ssh_command(&env, Some("ignored")), "ssh -v -o BatchMode=yes -o StrictHostKeyChecking=yes");
    }

    #[test]
    fn shell_program_reads_the_first_word() {
        assert_eq!(shell_program("'/usr/local/bin/my ssh' -x"), "my ssh");
        assert_eq!(shell_program("/usr/bin/ssh -i key"), "ssh");
        assert_eq!(shell_program("\"unterminated"), "");
    }

    #[test]
    fn bitbucket_fallback_uses_either_trusted_name_and_only_retries_transport_errors() {
        assert!(bitbucket_ssh("git@bitbucket.org:org/repo.git"));
        assert!(bitbucket_ssh("ssh://git@ssh.bitbucket.org/org/repo"));
        assert!(!bitbucket_ssh("https://bitbucket.org/org/repo"));
        assert!(!bitbucket_ssh("git@bitbucket.org.example:org/repo"));
        let command = bitbucket_command("probe -o BatchMode=yes -o StrictHostKeyChecking=yes");
        let script = format!(r#"probe() {{
            echo "$@"
            case "$*" in
                *HostKeyAlias=bitbucket.org*) [ "$trusted" = legacy ] && return 0;;
                *HostName=ssh.bitbucket.org*) [ "$trusted" = current ] && return 0;;
            esac
            return "$failure"
        }}
        {command} "$@""#);
        for (host, trusted, failure, count, status) in [
            ("bitbucket.org", "current", "255", 2, 0),
            ("bitbucket.org", "legacy", "255", 3, 0),
            ("ssh.bitbucket.org", "legacy", "255", 2, 0),
            ("bitbucket.org", "none", "255", 3, 255),
            ("bitbucket.org", "current", "1", 1, 1),
            ("example.org", "legacy", "255", 1, 255),
        ] {
            let output = Command::new("sh").args(["-c", &script, "sh", &format!("git@{host}"), "git-upload-pack 'org/name'"])
                .env("trusted", trusted).env("failure", failure).output().unwrap();
            let attempts = String::from_utf8(output.stdout).unwrap();
            assert_eq!(output.status.code(), Some(status), "{attempts}");
            assert_eq!(attempts.lines().count(), count);
            assert!(attempts.lines().all(|line| line.contains("StrictHostKeyChecking=yes") && line.ends_with("git-upload-pack 'org/name'")));
        }
    }

    #[test]
    fn plugin_git_pins_the_users_ssh_command() {
        let git = plugin_git(Path::new("/tmp/ceiling"), &SshSettings { command: Some("ssh -i /k".into()), variant: None });
        let ssh = git.env.get("GIT_SSH_COMMAND").unwrap();
        assert!(ssh.starts_with("CDPATH= cd -- "), "{ssh}");
        if crate::runtime_env::var("GIT_SSH_COMMAND").is_err() {
            assert!(ssh.ends_with("; ssh -i /k -o BatchMode=yes -o StrictHostKeyChecking=yes"), "{ssh}");
        }
        assert_eq!(git.env.get("GIT_CEILING_DIRECTORIES").as_deref(), Some("/tmp/ceiling"));
        assert_eq!(git.env.get("GIT_SSH"), None);
        assert!(git.in_checkout_args.windows(2).any(|pair| pair == ["-c", "protocol.ext.allow=never"]));
        assert!(git.pin_args.windows(4).any(|args| args == ["-c", "init.defaultRefFormat=files", "-c", "core.longpaths=true"]));
        assert_eq!(git.env.get("GIT_TEMPLATE_DIR").as_deref(), Some(""));
        assert!(git.in_checkout_args.windows(2).any(|args| args == ["-c", "init.templateDir="]));
    }

    #[test]
    fn path_keeps_absolute_entries() {
        assert_eq!(absolute_path("/usr/bin:bin::/bin"), "/usr/bin:/bin");
        assert_eq!(absolute_path("bin:."), "/dev/null");
    }

    #[cfg(unix)]
    #[test]
    fn stalled_install_git_is_reaped_with_its_pipe_holding_children() {
        let mut command = Command::new("/bin/sh");
        command.args(["-c", "sleep 10 & wait"]);
        let started = Instant::now();
        let run = run_with_timeout(&mut command, Some(Duration::from_millis(100))).unwrap();
        assert!(run.timed_out && !run.output.status.success());
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[cfg(unix)]
    #[test]
    fn timed_out_clone_retains_stderr_even_when_a_helper_keeps_the_pipe_open() {
        let mut command = Command::new("/bin/sh");
        command.args(["-c", "echo 'Cloning into fixture...' >&2; sleep 1 & exit 1"]);
        let run = run_with_timeout(&mut command, Some(Duration::from_millis(250))).unwrap();
        assert!(run.timed_out);
        assert_eq!(run.output.stderr, b"Cloning into fixture...\n");
    }
}
