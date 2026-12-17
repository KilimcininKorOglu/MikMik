use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

const SNAPSHOT_TIMEOUT: Duration = Duration::from_millis(10_000);
const STATUS_TIMEOUT: Duration = Duration::from_millis(2_000);
const MAX_OUTPUT: usize = 5_000_000;
const BATCH_BYTES: usize = 28_000;
const MAX_FILES: usize = 5;
const MAX_CHANGED: usize = 200;
const MAX_HUNK_LINES: usize = 400;
const MAX_HUNK_CHARS: usize = 64_000;
const MAX_SECTION: usize = 1_000_000;
const LARGE_FILE: u64 = 20_000_000;
const MAX_INDEX: u64 = 256_000_000;
const EMPTY_BLOBS: [&str; 2] = [
    "e69de29bb2d1d6434b8b29ae775ad8c2e48c5391",
    "473a0f4c3be8a93681a267e3b1e9a7dcda1185436fe141f7749120a303721813",
];
const TREE_MOVERS: [&str; 11] = [
    "checkout",
    "switch",
    "stash",
    "pull",
    "merge",
    "rebase",
    "reset",
    "restore",
    "clean",
    "cherry-pick",
    "revert",
];

const GIT_PREFIX: [&str; 11] = [
    "--literal-pathspecs",
    "-c",
    "core.hooksPath=/dev/null",
    "-c",
    "core.fsmonitor=",
    "-c",
    "core.askPass=",
    "-c",
    "core.quotePath=false",
    "-c",
    "core.safecrlf=false",
];

pub fn enabled(mode: &str, model: &str) -> bool {
    let by_source = crate::config::setting_by_source("bashEditDiffEnabled");
    let user_file = || {
        let text = std::fs::read_to_string(crate::config::config_dir().join("settings.json")).ok()?;
        serde_json::from_str::<Value>(&text).ok()?.get("bashEditDiffEnabled").cloned()
    };
    enabled_with(
        crate::env_registry::env_tri("CLAUDE_CODE_BASH_EDIT_DIFF"),
        &by_source,
        crate::config::setting_source_enabled("userSettings"),
        user_file,
        mode,
        || thrifty_sonic(model),
        || model_capability(model, "bash_edit_diff") == Some(true),
    )
}

fn enabled_with(
    env: Option<bool>,
    by_source: &[(String, Value)],
    user_read: bool,
    user_file: impl FnOnce() -> Option<Value>,
    mode: &str,
    thrifty: impl FnOnce() -> bool,
    capability: impl FnOnce() -> bool,
) -> bool {
    if let Some(flag) = env {
        return flag;
    }
    let of = |name: &str| by_source.iter().find(|(source, _)| source == name).map(|(_, value)| value.clone());
    let owner = ["policySettings", "flagSettings", "userSettings"]
        .into_iter()
        .filter(|name| *name != "userSettings" || user_read)
        .find_map(of)
        .or_else(|| {
            let user = if user_read { of("userSettings") } else { user_file() };
            (user == Some(Value::Bool(false))).then_some(Value::Bool(false))
        });
    let merged_off = by_source.last().is_some_and(|(_, value)| *value == Value::Bool(false));
    if owner == Some(Value::Bool(false)) || merged_off {
        return false;
    }
    if owner == Some(Value::Bool(true)) {
        return true;
    }
    if mode != "auto" && mode != "bypassPermissions" {
        return false;
    }
    thrifty() || capability()
}

static OWN_CLIENT_SENT_PROMPT: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub(crate) fn note_turn_client(platform: Option<&str>) {
    if platform.is_some_and(|platform| platform.starts_with("claude_code_")) {
        OWN_CLIENT_SENT_PROMPT.store(true, std::sync::atomic::Ordering::Relaxed);
    }
}

fn turned_on() -> bool {
    if crate::env_registry::env_tri("CLAUDE_CODE_BASH_EDIT_DIFF") == Some(true) {
        return true;
    }
    let by_source = crate::config::setting_by_source("bashEditDiffEnabled");
    let user_read = crate::config::setting_source_enabled("userSettings");
    ["policySettings", "flagSettings", "userSettings"]
        .into_iter()
        .filter(|name| *name != "userSettings" || user_read)
        .find_map(|name| by_source.iter().find(|(source, _)| source == name).map(|(_, value)| value.clone()))
        == Some(Value::Bool(true))
}

fn args() -> &'static [String] {
    crate::argv_fast::effective_args()
}

fn started_by_claude(env: &dyn Fn(&str) -> Option<String>, terminals: impl FnOnce() -> bool) -> bool {
    let on = |name: &str| env(name).is_some_and(|value| !value.is_empty());
    if on("CLAUDE_CODE_CHILD_SESSION") {
        return true;
    }
    if !on("CLAUDECODE") {
        return false;
    }
    on("CLAUDE_CODE_SKIP_PROMPT_HISTORY") || !terminals()
}

fn skip_gated_with(env: &dyn Fn(&str) -> Option<String>, terminals: impl FnOnce() -> bool, sdk_url: bool, interactive: bool, gate: impl FnOnce(bool) -> bool) -> bool {
    let remote = crate::env_registry::env_bool_in(env, "CLAUDE_CODE_REMOTE");
    let kind = env("CLAUDE_CODE_ENVIRONMENT_KIND");
    let cloud = remote && kind.is_none();
    let runner = remote && kind.as_deref() == Some("byoc") && env("CLAUDE_CODE_REMOTE_ENVIRONMENT_TYPE").as_deref() == Some("self_hosted");
    (cloud || runner) && !started_by_claude(env, terminals) && sdk_url && !interactive && gate(cloud)
}

fn new_result_only_print() -> bool {
    let Some(format) = crate::skills::print_output_format() else { return false };
    let args = args();
    let has = |names: &[&str]| args.iter().any(|arg| names.iter().any(|name| arg == name || arg.starts_with(&format!("{name}="))));
    let resumes = has(&["-c", "--continue", "-r", "--resume", "--teleport"]);
    let verbose = has(&["--verbose", "--sdk-url"]);
    !resumes && format != "stream-json" && (format != "json" || !verbose)
}

fn served_true(key: &str) -> bool {
    crate::config::growthbook_feature(key) == Some(Value::Bool(true))
}

pub(crate) struct Readers<'a> {
    pub outside: &'a dyn Fn() -> Option<&'static str>,
    pub sandbox_on: &'a dyn Fn() -> bool,
    pub subagent_at_work: &'a dyn Fn() -> bool,
}

pub(crate) fn needed(interactive: bool, readers: &Readers<'_>) -> bool {
    let result_only = new_result_only_print() && served_true("tengu_valiant_scone");
    let env = |name: &str| crate::runtime_env::var(name).ok();
    let terminals = || {
        use std::io::IsTerminal;
        std::io::stdin().is_terminal() || std::io::stdout().is_terminal()
    };
    let sdk_url = args().iter().any(|arg| arg == "--sdk-url" || arg.starts_with("--sdk-url="));
    let gate = |cloud: bool| if cloud { served_true("tengu_quiet_badger") } else { crate::flags::on("tengu_cozy_babbage") };
    if !result_only && !skip_gated_with(&env, terminals, sdk_url, interactive, gate) {
        return true;
    }
    turned_on()
        || OWN_CLIENT_SENT_PROMPT.load(std::sync::atomic::Ordering::Relaxed)
        || (readers.outside)().is_some()
        || (readers.sandbox_on)()
        || (result_only && crate::bridge::repl::connected())
        || (result_only && (readers.subagent_at_work)())
}

fn model_capability(model: &str, capability: &str) -> Option<bool> {
    crate::model::env_capability(model, capability)
        .or_else(|| crate::config::client_data_for(Some(model)).and_then(|data| data.get(capability)?.as_bool()))
        .or_else(|| crate::model::served::capability(model, capability))
        .or_else(|| crate::model::info(model).is_some_and(|row| row.capabilities.contains(&capability)).then_some(true))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BashFirst {
    Forced,
    Cohort,
    None,
}

fn agent_host_session() -> bool {
    !crate::skills::child_session()
        && crate::runtime_env::var("CLAUDE_CODE_ENTRYPOINT")
            .is_ok_and(|entry| matches!(entry.as_str(), "local-agent" | "local_agent" | "remote_cowork" | "remote_cowork_trigger"))
}

fn bash_first_assignment(model: &str) -> BashFirst {
    let capability = model_capability(model, "thrifty_sonic");
    if capability == Some(false) {
        return BashFirst::None;
    }
    let bundle = |name: &str| !agent_host_session() && model_capability(model, name) == Some(true);
    if bundle("fable_5_1_prompt_bundle")
        || bundle("opus_5_5_prompt_bundle")
        || crate::config::client_data_value("tengu_thrifty_sonic") == Some(Value::Bool(true))
        || capability == Some(true)
    {
        return BashFirst::Forced;
    }
    if crate::model::canonical(model) == "claude-opus-5" {
        BashFirst::Cohort
    } else {
        BashFirst::None
    }
}

fn thrifty_sonic(model: &str) -> bool {
    if let Some(flag) = crate::env_registry::env_tri("CLAUDE_CODE_THRIFTY_SONIC") {
        return flag;
    }
    static ASSIGNMENT: OnceLock<BashFirst> = OnceLock::new();
    match *ASSIGNMENT.get_or_init(|| bash_first_assignment(model)) {
        BashFirst::Forced => true,
        BashFirst::None => false,
        BashFirst::Cohort => crate::config::growthbook_feature("tengu_thrifty_sonic").is_some_and(|value| match value {
            Value::Bool(flag) => flag,
            Value::Number(number) => number.as_f64().is_some_and(|number| number != 0.0),
            Value::String(text) => !text.is_empty(),
            Value::Null => false,
            Value::Array(_) | Value::Object(_) => true,
        }),
    }
}

pub fn moves_tree(command: &str) -> bool {
    let bytes = command.as_bytes();
    let skip_space = |i: &mut usize| {
        while *i < bytes.len() && (bytes[*i] == b' ' || bytes[*i] == b'\t') {
            *i += 1;
        }
    };
    let mut i = 0;
    skip_space(&mut i);
    if command[i..].starts_with("sudo") {
        let mut j = i + 4;
        if j < bytes.len() && (bytes[j] == b' ' || bytes[j] == b'\t') {
            skip_space(&mut j);
            i = j;
        }
    }
    if !command[i..].starts_with("git") {
        return false;
    }
    i += 3;
    if i >= bytes.len() || (bytes[i] != b' ' && bytes[i] != b'\t') {
        return false;
    }
    skip_space(&mut i);
    let rest = &command[i..];
    let mut verb_len = 0;
    for verb in TREE_MOVERS {
        if rest.starts_with(verb) {
            let after = &rest[verb.len()..];
            if after.is_empty()
                || matches!(after.as_bytes()[0], b' ' | b'\t' | b'\n' | b'\r')
            {
                verb_len = verb.len();
                break;
            }
        }
    }
    if verb_len == 0 {
        return false;
    }
    i += verb_len;
    for _ in 0..16 {
        let save = i;
        skip_space(&mut i);
        if i == save || i >= bytes.len() {
            i = save;
            break;
        }
        let first = bytes[i];
        if !first.is_ascii_alphanumeric() && !b"._/@~^".contains(&first) {
            i = save;
            break;
        }
        i += 1;
        while i < bytes.len()
            && (bytes[i].is_ascii_alphanumeric() || b"._/@~^-".contains(&bytes[i]))
        {
            i += 1;
        }
    }
    command[i..].chars().all(char::is_whitespace)
}

pub fn may_write(command: &str) -> bool {
    if command.contains(['>', '`', '$', '\n', '\r', '<', '(', ')']) {
        return true;
    }
    for segment in command.split([';', '|', '&']) {
        let mut words = segment.split_whitespace().skip_while(|word| {
            is_assignment(word) || matches!(*word, "sudo" | "env" | "command" | "nice" | "time")
        });
        let Some(program) = words.next() else { continue };
        let args: Vec<&str> = words.collect();
        let program = program.rsplit('/').next().unwrap_or(program);
        if program == "git" {
            if !git_read_only(&args) {
                return true;
            }
            continue;
        }
        if program == "find" {
            if args.iter().any(|arg| {
                matches!(
                    *arg,
                    "-exec" | "-execdir" | "-ok" | "-okdir" | "-delete" | "-fprint" | "-fprintf"
                        | "-fls"
                )
            }) {
                return true;
            }
            continue;
        }
        if !READ_ONLY.contains(&program) {
            return true;
        }
    }
    false
}

const READ_ONLY: [&str; 42] = [
    "echo", "printf", "pwd", "true", "false", ":", "test", "[", "date", "uname", "whoami",
    "id", "which", "type", "ls", "cat", "head", "tail", "wc", "nl", "sort", "uniq", "cut",
    "grep", "rg", "stat", "file", "du", "df", "tree", "sleep", "expr", "basename", "dirname",
    "realpath", "readlink", "seq", "jq", "ps", "hostname", "uptime", "diff",
];

fn is_assignment(word: &str) -> bool {
    match word.split_once('=') {
        Some((name, _)) => {
            !name.is_empty()
                && name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
                && name
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_')
        }
        None => false,
    }
}

fn git_read_only(args: &[&str]) -> bool {
    if args.iter().any(|arg| arg.contains("--output")) {
        return false;
    }
    let Some(verb) = args.first().copied() else {
        return true;
    };
    let rest = &args[1..];
    let flags_only = rest.iter().all(|arg| arg.starts_with('-'));
    match verb {
        "status" | "log" | "diff" | "show" | "rev-parse" | "ls-files" | "ls-tree" | "cat-file"
        | "rev-list" | "show-ref" | "for-each-ref" | "blame" | "describe" | "shortlog"
        | "whatchanged" | "merge-base" | "name-rev" | "count-objects" | "grep" | "help"
        | "version" => true,
        "branch" | "tag" => flags_only,
        "remote" => rest.first().is_none_or(|arg| arg.starts_with('-')),
        "config" => rest.iter().all(|arg| {
            arg.starts_with('-')
                && !matches!(*arg, "-e" | "--edit" | "--unset" | "--add" | "--replace-all")
        }) && rest.iter().any(|arg| arg.starts_with("--get") || matches!(*arg, "-l" | "--list")),
        _ => false,
    }
}

pub struct Snapshot {
    root: PathBuf,
    git: GitDir,
    tree: String,
}

impl Snapshot {
    pub async fn diff(&self) -> Option<Value> {
        let Some(_read) = TreeRead::begin(&self.root) else { return Some(unavailable()) };
        let Some(tree) = read_tree(&self.git).await else {
            return Some(unavailable());
        };
        if tree == self.tree {
            return None;
        }
        let out = self
            .git
            .run(
                &[
                    "diff-tree",
                    "-r",
                    "--raw",
                    "-p",
                    "--no-color",
                    "--no-renames",
                    "--no-ext-diff",
                    "--no-textconv",
                    &self.tree,
                    &tree,
                ],
                &[],
                SNAPSHOT_TIMEOUT,
            )
            .await;
        match out {
            Some(out) if out.code == 0 => describe(&out.stdout, &self.root),
            _ => Some(unavailable()),
        }
    }
}

fn unavailable() -> Value {
    json!({ "files": [], "moreFiles": 0, "unavailable": true })
}

#[derive(Clone)]
struct GitDir {
    root: PathBuf,
    dir: PathBuf,
    config_global: PathBuf,
}

struct Out {
    stdout: String,
    code: i32,
}

impl GitDir {
    fn command(&self, args: &[&str], env: &[(&str, &str)]) -> tokio::process::Command {
        let mut cmd = crate::platform::command_async("git");
        for arg in GIT_PREFIX {
            cmd.arg(arg);
        }
        cmd.args(args)
            .current_dir(&self.root)
            .env("GIT_DIR", &self.dir)
            .env("GIT_WORK_TREE", &self.root)
            .env("GIT_CONFIG_GLOBAL", &self.config_global)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_ATTR_NOSYSTEM", "1")
            .env("GIT_NO_LAZY_FETCH", "1")
            .env("GIT_NO_REPLACE_OBJECTS", "1")
            .env("GIT_OPTIONAL_LOCKS", "0")
            .env("GIT_TERMINAL_PROMPT", "0")
            .env_remove("GIT_LITERAL_PATHSPECS")
            .env_remove("GIT_GLOB_PATHSPECS")
            .env_remove("GIT_NOGLOB_PATHSPECS")
            .env_remove("GIT_ICASE_PATHSPECS")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        for (key, value) in env {
            cmd.env(key, value);
        }
        crate::sandbox::helper_env::launch(&mut cmd);
        cmd
    }

    async fn run(
        &self,
        args: &[&str],
        env: &[(&str, &str)],
        timeout: Duration,
    ) -> Option<Out> {
        self.run_with_input(args, env, timeout, "").await
    }

    async fn run_with_input(
        &self,
        args: &[&str],
        env: &[(&str, &str)],
        timeout: Duration,
        input: &str,
    ) -> Option<Out> {
        self.run_checked(args, env, timeout, input).await.ok()
    }

    async fn run_checked(
        &self,
        args: &[&str],
        env: &[(&str, &str)],
        timeout: Duration,
        input: &str,
    ) -> Result<Out, bool> {
        use tokio::io::AsyncWriteExt;
        let mut child = self.command(args, env).spawn().map_err(|_| false)?;
        let mut stdin = child.stdin.take();
        let collect = async {
            if let Some(stdin) = stdin.as_mut() {
                let _ = stdin.write_all(input.as_bytes()).await;
                let _ = stdin.shutdown().await;
            }
            drop(stdin.take());
            let mut stdout = child.stdout.take()?;
            let mut buf = Vec::new();
            tokio::io::AsyncReadExt::read_to_end(&mut stdout, &mut buf)
                .await
                .ok()?;
            let status = child.wait().await.ok()?;
            Some((buf, status))
        };
        let (buf, status) = tokio::time::timeout(timeout, collect).await.map_err(|_| true)?.ok_or(false)?;
        if buf.len() > MAX_OUTPUT {
            return Err(false);
        }
        Ok(Out {
            stdout: String::from_utf8_lossy(&buf).into_owned(),
            code: status.code().unwrap_or(-1),
        })
    }

    async fn commit_tree(&self, tree: &str) -> bool {
        let out = self
            .run(
                &["commit-tree", tree, "-m", "snapshot"],
                &[
                    ("GIT_AUTHOR_NAME", "bash-edit-diff"),
                    ("GIT_AUTHOR_EMAIL", "bash-edit-diff@localhost"),
                    ("GIT_AUTHOR_DATE", "1000000000 +0000"),
                    ("GIT_COMMITTER_NAME", "bash-edit-diff"),
                    ("GIT_COMMITTER_EMAIL", "bash-edit-diff@localhost"),
                    ("GIT_COMMITTER_DATE", "1000000000 +0000"),
                ],
                STATUS_TIMEOUT,
            )
            .await;
        let Some(out) = out else { return false };
        let commit = out.stdout.trim();
        if out.code != 0 || !hex_oid(commit) {
            return false;
        }
        std::fs::write(self.dir.join("refs/heads/main"), format!("{commit}\n")).is_ok()
    }
}

fn write_new(path: &Path, text: &str) -> Option<()> {
    use std::io::Write;
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .ok()?;
    file.write_all(text.as_bytes()).ok()?;
    Some(())
}

fn read_capped(path: &Path, cap: usize) -> Option<String> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    if !meta.is_file() || meta.len() > cap as u64 {
        return None;
    }
    std::fs::read_to_string(path).ok()
}

async fn rev_parse(cwd: &Path, args: &[&str]) -> Option<PathBuf> {
    let out = crate::sandbox::helper_env::launch(crate::platform::command_async("git")
        .args(args)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .kill_on_drop(true))
        .output()
        .await
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if text.is_empty() {
        return None;
    }
    let path = PathBuf::from(&text);
    Some(crate::platform::canonicalize_async(&path).await.unwrap_or(path))
}

async fn repo_root(cwd: &Path) -> Option<PathBuf> {
    if !git_could_find_repository(cwd) {
        return None;
    }
    rev_parse(cwd, &["rev-parse", "--show-toplevel"]).await
}

fn git_could_find_repository(cwd: &Path) -> bool {
    !cwd.is_absolute()
        || ["GIT_DIR", "GIT_WORK_TREE", "GIT_COMMON_DIR", "GIT_OBJECT_DIRECTORY"].iter().any(|name| crate::runtime_env::var_os(name).is_some())
        || cwd.ancestors().any(|dir| {
            dir.join(".git").symlink_metadata().is_ok()
                || (dir.join("HEAD").is_file()
                    && (dir.join("commondir").symlink_metadata().is_ok() || (dir.join("objects").is_dir() && dir.join("refs").is_dir())))
        })
}

fn common_objects(dir: &Path) -> PathBuf {
    let common = std::fs::read_to_string(dir.join("commondir"))
        .ok()
        .map(|text| {
            let path = PathBuf::from(text.trim());
            if path.is_absolute() {
                path
            } else {
                dir.join(path)
            }
        })
        .and_then(|path| crate::platform::canonicalize(path).ok())
        .unwrap_or_else(|| dir.to_path_buf());
    common.join("objects")
}

fn uses_sha256(objects: &Path, private_config: &Path) -> bool {
    let dir_config = objects
        .parent()
        .map(|p| p.join("config"))
        .and_then(|p| read_capped(&p, 65_536));
    let text = dir_config.or_else(|| read_capped(private_config, 65_536));
    let Some(text) = text else { return false };
    text.lines().any(|line| {
        let lower = line.to_ascii_lowercase();
        match lower.split_once("objectformat") {
            Some((_, rest)) => {
                let rest = rest.trim_start();
                rest.starts_with('=') && rest[1..].trim().starts_with("sha256")
            }
            None => false,
        }
    })
}

fn temp_base() -> PathBuf {
    crate::runtime_env::temp_dir().join("claude-bash-edit-diff")
}

static DIRS: OnceLock<Mutex<HashMap<PathBuf, GitDir>>> = OnceLock::new();
static SEEN: OnceLock<Mutex<HashSet<PathBuf>>> = OnceLock::new();

fn seen() -> &'static Mutex<HashSet<PathBuf>> {
    SEEN.get_or_init(|| Mutex::new(HashSet::new()))
}

pub fn warmed(cwd: &Path) -> bool {
    seen().lock().unwrap().contains(cwd)
}

pub fn mark_warmed(cwd: &Path) {
    seen().lock().unwrap().insert(cwd.to_path_buf());
}

fn dirs() -> &'static Mutex<HashMap<PathBuf, GitDir>> {
    DIRS.get_or_init(|| Mutex::new(HashMap::new()))
}

pub fn cleanup() {
    let mut map = dirs().lock().unwrap();
    for git in map.values() {
        let _ = std::fs::remove_dir_all(&git.dir);
    }
    map.clear();
    let _ = std::fs::remove_dir_all(temp_base());
}

async fn private_git(root: PathBuf, gitdir: &Path) -> Option<GitDir> {
    let objects = common_objects(gitdir);
    if !objects.is_dir() {
        return None;
    }
    let base = temp_base();
    std::fs::create_dir_all(&base).ok()?;
    let name = format!(
        "{}-{:08x}-{:08x}",
        std::process::id(),
        fnv(&root.to_string_lossy()),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.subsec_nanos())
            .unwrap_or(0)
    );
    let dir = base.join(name);
    std::fs::create_dir(&dir).ok()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
    }
    std::fs::create_dir_all(dir.join("objects/info")).ok()?;
    std::fs::create_dir_all(dir.join("refs/heads")).ok()?;
    std::fs::create_dir_all(dir.join("info")).ok()?;

    let sha256 = uses_sha256(&objects, &dir.join("config"));
    write_new(&dir.join("HEAD"), "ref: refs/heads/main\n")?;
    write_new(
        &dir.join("config"),
        &format!(
            "[core]\n\trepositoryformatversion = {}\n\tbare = false\n\tlogallrefupdates = false\n\tuntrackedCache = true\n{}",
            if sha256 { 1 } else { 0 },
            if sha256 {
                "[extensions]\n\tobjectformat = sha256\n"
            } else {
                ""
            }
        ),
    )?;
    write_new(
        &dir.join("objects/info/alternates"),
        &format!("{}\n", objects.display()),
    )?;
    write_new(
        &dir.join("info/attributes"),
        "* -filter -working-tree-encoding -text -eol -ident !diff\n",
    )?;
    let exclude = objects
        .parent()
        .and_then(|p| read_capped(&p.join("info/exclude"), 65_536))
        .unwrap_or_default();
    write_new(&dir.join("info/exclude"), &exclude)?;

    let excludes = crate::sandbox::helper_env::launch(crate::platform::command("git")
        .args(["config", "--get", "--path", "core.excludesFile"])
        .current_dir(&dir)
        .env("GIT_DIR", &dir)
        .env("GIT_TERMINAL_PROMPT", "0"))
        .output()
        .ok()
        .filter(|out| out.status.success())
        .map(|out| String::from_utf8_lossy(&out.stdout).trim().to_string())
        .filter(|text| !text.is_empty() && !text.contains(['\0', '\r', '\n']));
    let global = excludes
        .map(|path| {
            format!(
                "[core]\n\texcludesFile = \"{}\"\n",
                path.chars()
                    .flat_map(|c| {
                        if c == '"' || c == '\\' {
                            vec!['\\', c]
                        } else {
                            vec![c]
                        }
                    })
                    .collect::<String>()
            )
        })
        .unwrap_or_default();
    write_new(&dir.join("config.global"), &global)?;

    let git = GitDir {
        root,
        config_global: dir.join("config.global"),
        dir,
    };

    let _ = std::fs::remove_file(git.dir.join("index.lock"));
    let index = gitdir.join("index");
    if let Ok(meta) = std::fs::symlink_metadata(&index) {
        if meta.is_file() && meta.len() <= MAX_INDEX {
            let _ = std::fs::copy(&index, git.dir.join("index"));
            let valid = match git
                .run(&["ls-files", "-z", "--stage"], &[], SNAPSHOT_TIMEOUT)
                .await
            {
                Some(out) => out.code == 0 && stage_valid(&out.stdout),
                None => false,
            };
            if !valid {
                let _ = std::fs::remove_file(git.dir.join("index"));
            }
        }
    }
    Some(git)
}

fn stage_valid(stdout: &str) -> bool {
    for record in stdout.split('\0') {
        if record.is_empty() {
            continue;
        }
        let Some((meta, path)) = record.split_once('\t') else {
            return false;
        };
        let stage = meta.split(' ').next_back().unwrap_or("");
        if stage != "0" || !valid_path(path) {
            return false;
        }
    }
    true
}

fn fnv(text: &str) -> u32 {
    let mut hash: u32 = 0x811c9dc5;
    for byte in text.bytes() {
        hash ^= byte as u32;
        hash = hash.wrapping_mul(0x01000193);
    }
    hash
}

async fn tree_now(git: &GitDir, timeout: Duration) -> Result<String, bool> {
    let _ = std::fs::remove_file(git.dir.join("index.lock"));
    let status = git
        .run_checked(
            &[
                "status",
                "--porcelain=v2",
                "-z",
                "--untracked-files=normal",
                "--ignored=no",
                "--no-renames",
                "--ignore-submodules=all",
            ],
            &[("GIT_OPTIONAL_LOCKS", "1")],
            timeout,
            "",
        )
        .await?;
    if status.code != 0 {
        return Err(false);
    }
    tree_after_status(git, &status.stdout, timeout).await.ok_or(false)
}

async fn tree_after_status(git: &GitDir, status: &str, timeout: Duration) -> Option<String> {
    let (mut changed, deleted, dirs) = parse_status(status);
    for batch in batches(&dirs) {
        let mut args = vec!["ls-files", "-z", "--others", "--exclude-standard", "--"];
        args.extend(batch.iter().map(String::as_str));
        let out = git.run(&args, &[], timeout).await?;
        if out.code != 0 {
            return None;
        }
        for path in out.stdout.split('\0') {
            if !path.is_empty() && !path.ends_with('/') && valid_path(path) {
                changed.push(path.to_string());
            }
        }
    }
    let root = git.root.clone();
    let (tracked, removed) = tokio::task::spawn_blocking(move || {
        let mut parents = HashMap::new();
        let tracked: Vec<String> = changed
            .into_iter()
            .filter(|path| {
                parents_exist(&root, path, &mut parents) && matches!(probe(&root.join(path)), Probe::Regular)
            })
            .collect();
        let removed: Vec<String> = deleted.into_iter().filter(|path| parents_exist(&root, path, &mut parents)).collect();
        (tracked, removed)
    })
    .await
    .ok()?;
    for (paths, flags) in [
        (&removed, ["--force-remove", ""].as_slice()),
        (&tracked, ["--add", "--remove"].as_slice()),
    ] {
        if paths.is_empty() {
            continue;
        }
        let mut args = vec!["update-index"];
        args.extend(flags.iter().copied().filter(|f| !f.is_empty()));
        args.push("-z");
        args.push("--stdin");
        let mut input = String::new();
        for path in paths.iter() {
            input.push_str(path);
            input.push('\0');
        }
        let out = git
            .run_with_input(&args, &[], timeout, &input)
            .await?;
        if out.code != 0 {
            return None;
        }
    }
    let out = git.run(&["write-tree"], &[], timeout).await?;
    if out.code != 0 {
        return None;
    }
    let tree = out.stdout.trim().to_string();
    if !hex_oid(&tree) || !git.commit_tree(&tree).await {
        return None;
    }
    Some(tree)
}

fn batches(paths: &[String]) -> Vec<Vec<String>> {
    let mut out = Vec::new();
    let mut batch = Vec::new();
    let mut size = 0usize;
    for path in paths {
        let cost = path.len() + 3 + path.matches('"').count() + path.matches('\\').count();
        if !batch.is_empty() && size + cost > BATCH_BYTES {
            out.push(std::mem::take(&mut batch));
            size = 0;
        }
        batch.push(path.clone());
        size += cost;
    }
    if !batch.is_empty() {
        out.push(batch);
    }
    out
}

fn parse_status(stdout: &str) -> (Vec<String>, Vec<String>, Vec<String>) {
    let mut changed = Vec::new();
    let mut deleted = Vec::new();
    let mut dirs = Vec::new();
    for record in stdout.split('\0') {
        if record.is_empty() {
            continue;
        }
        if let Some(rest) = record.strip_prefix("? ") {
            let is_dir = rest.ends_with('/');
            let base = if is_dir { &rest[..rest.len() - 1] } else { rest };
            if valid_path(base) {
                if is_dir {
                    dirs.push(rest.to_string());
                } else {
                    changed.push(rest.to_string());
                }
            }
        } else if record.starts_with("1 ") || record.starts_with("u ") {
            let fields = if record.starts_with("1 ") { 9 } else { 11 };
            let mut offset = 0usize;
            let mut broken = false;
            for _ in 0..fields - 1 {
                match record[offset..].find(' ') {
                    Some(at) => offset += at + 1,
                    None => {
                        broken = true;
                        break;
                    }
                }
            }
            if broken || offset >= record.len() {
                continue;
            }
            let path = &record[offset..];
            let state = record.as_bytes().get(3).copied().unwrap_or(b'.');
            if state == b'.' || !valid_path(path) {
                continue;
            }
            if state == b'D' {
                deleted.push(path.to_string());
            } else {
                changed.push(path.to_string());
            }
        }
    }
    (changed, deleted, dirs)
}

enum Probe {
    Regular,
    Large,
    Unreadable,
    Other,
}

fn probe(path: &Path) -> Probe {
    let meta = match std::fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(e) => {
            return match e.kind() {
                std::io::ErrorKind::PermissionDenied => Probe::Unreadable,
                _ => Probe::Regular,
            }
        }
    };
    if meta.is_symlink() {
        return Probe::Regular;
    }
    if !meta.is_file() {
        return Probe::Other;
    }
    if meta.len() > LARGE_FILE {
        return Probe::Large;
    }
    match std::fs::File::open(path) {
        Ok(_) => Probe::Regular,
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => Probe::Unreadable,
        Err(_) => Probe::Other,
    }
}

fn parents_exist(root: &Path, rel: &str, cache: &mut HashMap<PathBuf, bool>) -> bool {
    let parts: Vec<&str> = rel.split('/').collect();
    let mut dir = root.to_path_buf();
    for part in &parts[..parts.len().saturating_sub(1)] {
        dir = dir.join(part);
        let known = *cache.entry(dir.clone()).or_insert_with(|| {
            std::fs::symlink_metadata(&dir).is_ok_and(|m| m.is_dir())
        });
        if !known {
            return false;
        }
    }
    true
}

pub fn valid_path(path: &str) -> bool {
    if path.is_empty() || path.starts_with('/') {
        return false;
    }
    if path.chars().any(|c| {
        c.is_control() || ('\u{7f}'..='\u{9f}').contains(&c) || c == '\u{2028}' || c == '\u{2029}'
    }) {
        return false;
    }
    path.split('/').all(|segment| {
        if segment.is_empty() || segment == "." || segment == ".." {
            return false;
        }
        let lower = segment.to_ascii_lowercase();
        let trimmed = lower.trim_end_matches(['.', ' ']);
        if trimmed == ".git" {
            return false;
        }
        match trimmed.strip_prefix("git~") {
            Some(rest) => !(!rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit())),
            None => true,
        }
    })
}

fn hex_oid(text: &str) -> bool {
    (40..=64).contains(&text.len()) && text.chars().all(|c| c.is_ascii_hexdigit())
}

fn empty_blob(hash: &str) -> bool {
    EMPTY_BLOBS.iter().any(|blob| blob.starts_with(hash))
}

struct Hunk {
    old_start: u64,
    old_lines: u64,
    new_start: u64,
    new_lines: u64,
    lines: Vec<String>,
}

fn describe(diff: &str, root: &Path) -> Option<Value> {
    let mut order: Vec<String> = Vec::new();
    let mut status: HashMap<String, char> = HashMap::new();
    let mut empty: HashSet<String> = HashSet::new();
    for line in diff.split('\n') {
        let Some((old_sha, new_sha, state, raw_path)) = raw_line(line) else {
            continue;
        };
        let path = if raw_path.starts_with('"') && raw_path.ends_with('"') {
            unquote(&raw_path[1..raw_path.len() - 1])
        } else {
            raw_path
        };
        if !valid_path(&path) {
            continue;
        }
        if !status.contains_key(&path) {
            order.push(path.clone());
        }
        status.insert(path.clone(), state);
        if (state == 'A' && empty_blob(&new_sha)) || (state == 'D' && empty_blob(&old_sha)) {
            empty.insert(path);
        }
    }
    let hunks = parse_hunks(diff);
    if order.is_empty() && hunks.is_empty() {
        return None;
    }
    let mut files: Vec<Value> = Vec::new();
    for path in order.iter().filter(|p| empty.contains(*p)) {
        if files.len() >= MAX_FILES {
            break;
        }
        let mut file = Map::new();
        file.insert("filePath".into(), json!(root.join(path)));
        file.insert("hunks".into(), json!([]));
        if status.get(path) == Some(&'A') {
            file.insert("created".into(), json!(true));
        } else {
            file.insert("deleted".into(), json!(true));
        }
        files.push(Value::Object(file));
    }
    for (path, hunks) in &hunks {
        if files.len() >= MAX_FILES {
            break;
        }
        let total: usize = hunks.iter().map(|h| h.lines.len()).sum();
        if !fits(hunks) || total >= MAX_HUNK_LINES {
            continue;
        }
        let Some(state) = status.get(path) else {
            continue;
        };
        let hunks: Vec<Value> = hunks
            .iter()
            .map(|hunk| {
                json!({
                    "oldStart": hunk.old_start,
                    "oldLines": hunk.old_lines,
                    "newStart": hunk.new_start,
                    "newLines": hunk.new_lines,
                    "lines": hunk.lines.iter().filter(|l| !l.is_empty()).collect::<Vec<_>>(),
                })
            })
            .collect();
        let mut file = Map::new();
        file.insert("filePath".into(), json!(root.join(path)));
        file.insert("hunks".into(), Value::Array(hunks));
        if *state == 'A' {
            file.insert("created".into(), json!(true));
        }
        if *state == 'D' {
            file.insert("deleted".into(), json!(true));
        }
        files.push(Value::Object(file));
    }
    let more = order.len().max(hunks.len()).saturating_sub(files.len());
    let changed: Vec<Value> = order
        .iter()
        .take(MAX_CHANGED)
        .map(|path| json!(root.join(path)))
        .collect();
    let mut value = Map::new();
    value.insert("files".into(), Value::Array(files));
    value.insert("moreFiles".into(), json!(more));
    let mut created = Vec::new();
    let mut deleted = Vec::new();
    for (path, absolute) in order.iter().zip(&changed) {
        match status.get(path) {
            Some('A') => created.push(absolute.clone()),
            Some('D') => deleted.push(absolute.clone()),
            _ => {}
        }
    }
    value.insert("changedFiles".into(), Value::Array(changed));
    if !created.is_empty() {
        value.insert("createdFiles".into(), Value::Array(created));
    }
    if !deleted.is_empty() {
        value.insert("deletedFiles".into(), Value::Array(deleted));
    }
    value.insert("screened".into(), Value::Bool(false));
    Some(Value::Object(value))
}

fn fits(hunks: &[Hunk]) -> bool {
    let lines: usize = hunks.iter().map(|h| h.lines.len()).sum();
    let chars: usize = hunks
        .iter()
        .flat_map(|h| h.lines.iter())
        .map(String::len)
        .sum();
    lines <= MAX_HUNK_LINES && chars <= MAX_HUNK_CHARS
}

fn raw_line(line: &str) -> Option<(String, String, char, String)> {
    let rest = line.strip_prefix(':')?;
    let mut fields = rest.splitn(5, ' ');
    let old_mode = fields.next()?;
    let new_mode = fields.next()?;
    let old_sha = fields.next()?;
    let new_sha = fields.next()?;
    let tail = fields.next()?;
    if old_mode.len() != 6 || new_mode.len() != 6 {
        return None;
    }
    if !old_mode.bytes().all(|b| b.is_ascii_digit())
        || !new_mode.bytes().all(|b| b.is_ascii_digit())
        || old_sha.is_empty()
        || new_sha.is_empty()
    {
        return None;
    }
    let (state, path) = tail.split_once('\t')?;
    let state = state.chars().next()?;
    if !state.is_ascii_uppercase() {
        return None;
    }
    Some((
        old_sha.to_string(),
        new_sha.to_string(),
        state,
        path.to_string(),
    ))
}

fn unquote(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::new();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c != '\\' {
            out.push(c);
            i += 1;
            continue;
        }
        let octal: String = chars[i + 1..(i + 4).min(chars.len())].iter().collect();
        if octal.len() == 3 && octal.chars().all(|c| ('0'..='3').contains(&c)) {
            let value = u32::from_str_radix(&octal, 8).unwrap_or(0) as u8;
            out.push(value as char);
            i += 4;
            continue;
        }
        let mapped = match chars.get(i + 1) {
            Some('n') => Some('\n'),
            Some('t') => Some('\t'),
            Some('r') => Some('\r'),
            Some('b') => Some('\u{8}'),
            Some('a') => Some('\u{7}'),
            Some('f') => Some('\u{c}'),
            Some('v') => Some('\u{b}'),
            Some('"') => Some('"'),
            Some('\\') => Some('\\'),
            _ => None,
        };
        match mapped {
            Some(ch) => {
                out.push(ch);
                i += 2;
            }
            None => {
                out.push('\\');
                i += 1;
            }
        }
    }
    out
}

fn parse_hunks(diff: &str) -> Vec<(String, Vec<Hunk>)> {
    let mut out: Vec<(String, Vec<Hunk>)> = Vec::new();
    if diff.trim().is_empty() {
        return out;
    }
    let mut sections: Vec<Vec<&str>> = Vec::new();
    let mut current: Vec<&str> = Vec::new();
    for line in diff.split('\n') {
        if let Some(rest) = line.strip_prefix("diff --git ") {
            if !current.is_empty() {
                sections.push(std::mem::take(&mut current));
            }
            current.push(rest);
        } else if !current.is_empty() {
            current.push(line);
        }
    }
    if !current.is_empty() {
        sections.push(current);
    }
    for section in sections {
        if out.len() >= 50 {
            break;
        }
        let Some(first) = section.first() else { continue };
        let Some(path) = header_path(first) else {
            continue;
        };
        let length: usize = section.iter().map(|l| l.len() + 1).sum();
        if length > MAX_SECTION {
            continue;
        }
        let mut hunks: Vec<Hunk> = Vec::new();
        let mut open: Option<Hunk> = None;
        let mut count = 0usize;
        for line in section.iter().skip(1) {
            if let Some((old_start, old_lines, new_start, new_lines)) = hunk_header(line) {
                if let Some(hunk) = open.take() {
                    hunks.push(hunk);
                }
                open = Some(Hunk {
                    old_start,
                    old_lines,
                    new_start,
                    new_lines,
                    lines: Vec::new(),
                });
                continue;
            }
            if open.is_none()
                && (line.starts_with("index ")
                    || line.starts_with("---")
                    || line.starts_with("+++")
                    || line.starts_with("new file")
                    || line.starts_with("deleted file")
                    || line.starts_with("old mode")
                    || line.starts_with("new mode")
                    || line.starts_with("Binary files"))
            {
                continue;
            }
            if let Some(hunk) = open.as_mut() {
                if line.starts_with('+')
                    || line.starts_with('-')
                    || line.starts_with(' ')
                    || line.is_empty()
                {
                    if count < MAX_HUNK_LINES {
                        hunk.lines.push((*line).to_string());
                        count += 1;
                    }
                }
            }
        }
        if let Some(hunk) = open.take() {
            hunks.push(hunk);
        }
        if !hunks.is_empty() {
            out.push((path, hunks));
        }
    }
    out
}

fn hunk_header(line: &str) -> Option<(u64, u64, u64, u64)> {
    let rest = line.strip_prefix("@@ -")?;
    let end = rest.find(" @@")?;
    let (old, new) = rest[..end].split_once(" +")?;
    let parse = |text: &str| -> Option<(u64, u64)> {
        match text.split_once(',') {
            Some((start, count)) => Some((start.parse().ok()?, count.parse().ok()?)),
            None => Some((text.parse().ok()?, 1)),
        }
    };
    let (old_start, old_lines) = parse(old)?;
    let (new_start, new_lines) = parse(new)?;
    Some((old_start, old_lines, new_start, new_lines))
}

fn header_path(header: &str) -> Option<String> {
    if let Some(rest) = header.strip_prefix("a/") {
        for (i, _) in rest.match_indices(" b/") {
            if rest[..i] == rest[i + 3..] {
                return Some(rest[..i].to_string());
            }
        }
        return None;
    }
    if let Some(rest) = header.strip_prefix("\"a/") {
        let (first, tail) = split_quoted(rest)?;
        let tail = tail.strip_prefix(" \"b/")?;
        let (second, _) = split_quoted(tail)?;
        if first != second {
            return None;
        }
        return Some(unquote(&first));
    }
    None
}

fn split_quoted(text: &str) -> Option<(String, &str)> {
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => i += 2,
            b'"' => return Some((text[..i].to_string(), &text[i + 1..])),
            _ => i += 1,
        }
    }
    None
}

const QUICK_READ: Duration = Duration::from_millis(if cfg!(windows) { 2000 } else { 750 });
const FIRST_READ: Duration = Duration::from_millis(10_000);
const GIVE_UP_FAILURES: u32 = 2;
const GIVE_UP_TRIES: u32 = 8;

#[derive(Default)]
struct Tries {
    failures: u32,
    tries: u32,
}

static TRIES: std::sync::LazyLock<Mutex<HashMap<PathBuf, Tries>>> = std::sync::LazyLock::new(|| Mutex::new(HashMap::new()));
static READ: std::sync::LazyLock<Mutex<HashSet<PathBuf>>> = std::sync::LazyLock::new(|| Mutex::new(HashSet::new()));

fn tries() -> std::sync::MutexGuard<'static, HashMap<PathBuf, Tries>> {
    TRIES.lock().unwrap_or_else(|error| error.into_inner())
}

fn read_dirs() -> std::sync::MutexGuard<'static, HashSet<PathBuf>> {
    READ.lock().unwrap_or_else(|error| error.into_inner())
}

fn gave_up(root: &Path) -> bool {
    let tries = tries();
    tries.get(root).is_some_and(|state| {
        state.failures >= GIVE_UP_FAILURES || crate::flags::on("tengu_snug_catmull") && state.tries >= GIVE_UP_TRIES
    })
}

fn note_failure(root: &Path) {
    let before = gave_up(root);
    {
        let mut tries = tries();
        let state = tries.entry(root.to_path_buf()).or_default();
        state.failures += 1;
        state.tries += 1;
    }
    if !before && gave_up(root) {
        crate::skills::debug_log_line(&format!("bashEditDiff: giving up on {} for this session", root.display()));
    }
}

fn may_read_again(root: &Path) -> bool {
    if !crate::flags::on("tengu_snug_catmull") {
        return false;
    }
    let mut tries = tries();
    let state = tries.entry(root.to_path_buf()).or_default();
    if state.tries + 1 >= GIVE_UP_TRIES {
        return false;
    }
    state.tries += 1;
    true
}

// The private index is shared. An optional diff must not queue a shell
// behind every other agent reading that index.
static READING: std::sync::LazyLock<Mutex<HashSet<PathBuf>>> = std::sync::LazyLock::new(|| Mutex::new(HashSet::new()));

struct TreeRead<'a>(&'a Path);

impl<'a> TreeRead<'a> {
    fn begin(root: &'a Path) -> Option<Self> {
        let mut reading = READING.lock().unwrap_or_else(|error| error.into_inner());
        if reading.contains(root) {
            return None;
        }
        reading.insert(root.to_path_buf());
        Some(Self(root))
    }
}

impl Drop for TreeRead<'_> {
    fn drop(&mut self) {
        READING.lock().unwrap_or_else(|error| error.into_inner()).remove(self.0);
    }
}

async fn read_tree(git: &GitDir) -> Option<String> {
    let quick = read_dirs().contains(&git.dir);
    let timeout = if quick { QUICK_READ } else { FIRST_READ };
    match tree_now(git, timeout).await {
        Ok(tree) => {
            read_dirs().insert(git.dir.clone());
            let given_up = gave_up(&git.root);
            if let Some(state) = tries().get_mut(&git.root) {
                state.failures = 0;
                if quick && !given_up {
                    state.tries = 0;
                }
            }
            Some(tree)
        }
        Err(true) if quick && may_read_again(&git.root) => {
            crate::skills::debug_log_line(&format!(
                "bashEditDiff: status ran past {} ms; keeping the private directory, and the next read gets longer",
                QUICK_READ.as_millis()
            ));
            read_dirs().remove(&git.dir);
            None
        }
        Err(timed_out) => {
            crate::skills::debug_log_line(if timed_out { "bashEditDiff: status timed out" } else { "bashEditDiff: could not read the tree" });
            read_dirs().remove(&git.dir);
            let dropped = {
                let mut dirs = dirs().lock().unwrap();
                let ours = dirs.get(&git.root).is_some_and(|cached| cached.dir == git.dir);
                if ours {
                    dirs.remove(&git.root);
                }
                ours
            };
            if dropped {
                let _ = std::fs::remove_dir_all(&git.dir);
                note_failure(&git.root);
            }
            None
        }
    }
}

pub async fn snapshot(cwd: &Path) -> Option<Snapshot> {
    let root = repo_root(cwd).await?;
    if gave_up(&root) {
        return None;
    }
    let read = TreeRead::begin(&root)?;
    let cached = dirs().lock().unwrap().get(&root).cloned();
    let git = match cached {
        Some(git) => git,
        None => {
            let gitdir = rev_parse(cwd, &["rev-parse", "--absolute-git-dir"]).await?;
            let Some(git) = private_git(root.clone(), &gitdir).await else {
                note_failure(&root);
                return None;
            };
            dirs().lock().unwrap().insert(root.clone(), git.clone());
            git
        }
    };
    let tree = read_tree(&git).await?;
    drop(read);
    Some(Snapshot { root, git, tree })
}

#[cfg(test)]
mod give_up_tests {
    use super::*;

    #[test]
    fn parallel_shells_skip_only_the_busy_repository() {
        let root = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        let read = TreeRead::begin(&root).unwrap();
        assert!(TreeRead::begin(&root).is_none());
        assert!(TreeRead::begin(&root.join("other")).is_some());
        drop(read);
        assert!(TreeRead::begin(&root).is_some());
    }

    #[test]
    fn two_failed_directories_give_a_repository_up() {
        let root = std::env::temp_dir().join(format!("bashdiff-give-up-{}", uuid::Uuid::new_v4()));
        note_failure(&root);
        assert!(!gave_up(&root));
        tries().get_mut(&root).unwrap().failures = 0;
        note_failure(&root);
        assert!(!gave_up(&root));
        note_failure(&root);
        assert!(gave_up(&root));
    }

    #[test]
    fn eight_tries_without_a_quick_success_give_a_repository_up() {
        if !crate::flags::on("tengu_snug_catmull") {
            return;
        }
        let root = std::env::temp_dir().join(format!("bashdiff-tries-{}", uuid::Uuid::new_v4()));
        let allowed = (0..10).take_while(|_| may_read_again(&root)).count();
        assert_eq!(allowed, 7);
        assert!(!gave_up(&root));
        note_failure(&root);
        assert!(gave_up(&root));
    }
}

#[cfg(test)]
mod enabled_tests {
    use super::*;
    use serde_json::json;

    fn sources(entries: &[(&str, Value)]) -> Vec<(String, Value)> {
        entries.iter().map(|(name, value)| (name.to_string(), value.clone())).collect()
    }

    #[test]
    fn bash_edit_diff_follows_the_variable_then_trusted_settings_then_the_mode() {
        let never = || -> Option<Value> { panic!("the user's file is read only when its source is left out") };
        let yes = || true;
        let no = || false;
        let none: Vec<(String, Value)> = Vec::new();
        let policy_on = sources(&[("policySettings", json!(true))]);
        assert!(!enabled_with(Some(false), &policy_on, true, never, "auto", yes, yes), "the variable decides first");
        assert!(enabled_with(Some(true), &none, true, never, "default", no, no));

        assert!(enabled_with(None, &policy_on, true, never, "default", no, no), "managed true tracks in any mode");
        assert!(enabled_with(None, &sources(&[("userSettings", json!(true))]), true, never, "plan", no, no));
        assert!(
            !enabled_with(None, &sources(&[("userSettings", json!(false))]), true, never, "auto", yes, yes),
            "the user's false turns it off"
        );
        assert!(
            !enabled_with(None, &sources(&[("projectSettings", json!(false))]), true, never, "bypassPermissions", yes, yes),
            "a project's false is the merged value"
        );
        assert!(
            !enabled_with(None, &sources(&[("projectSettings", json!(true))]), true, never, "default", yes, yes),
            "a project cannot turn it on"
        );
        assert!(
            enabled_with(None, &sources(&[("projectSettings", json!(false)), ("policySettings", json!(true))]), true, never, "default", no, no),
            "managed true outranks a project's false"
        );
        assert!(
            !enabled_with(None, &sources(&[("userSettings", json!(true)), ("localSettings", json!(false))]), true, never, "default", no, no),
            "a local false merged over the user's true turns it off"
        );

        assert!(!enabled_with(None, &none, false, || Some(json!(false)), "auto", yes, yes));
        assert!(!enabled_with(None, &none, false, || Some(json!(true)), "default", yes, yes));
        assert!(enabled_with(None, &none, false, || Some(json!(true)), "auto", yes, no));

        assert!(!enabled_with(None, &none, true, never, "default", yes, yes), "other modes need a setting");
        assert!(enabled_with(None, &none, true, never, "auto", yes, no), "a bash-first session tracks");
        assert!(enabled_with(None, &none, true, never, "bypassPermissions", no, yes), "so does a model with the capability");
        assert!(!enabled_with(None, &none, true, never, "auto", no, no));
    }

    #[test]
    fn a_runner_print_session_with_its_sdk_url_is_the_one_whose_diffs_can_be_skipped() {
        let env_of = |pairs: &'static [(&'static str, &'static str)]| move |name: &str| pairs.iter().find(|(key, _)| *key == name).map(|(_, value)| value.to_string());
        let runner = env_of(&[("CLAUDE_CODE_REMOTE", "true"), ("CLAUDE_CODE_ENVIRONMENT_KIND", "byoc"), ("CLAUDE_CODE_REMOTE_ENVIRONMENT_TYPE", "self_hosted")]);
        let cloud = env_of(&[("CLAUDE_CODE_REMOTE", "true")]);
        let laptop = env_of(&[]);
        let nested = env_of(&[("CLAUDE_CODE_REMOTE", "true"), ("CLAUDE_CODE_ENVIRONMENT_KIND", "byoc"), ("CLAUDE_CODE_REMOTE_ENVIRONMENT_TYPE", "self_hosted"), ("CLAUDE_CODE_CHILD_SESSION", "1")]);
        let defaults = |cloud: bool| !cloud;
        let no_tty = || false;
        assert!(skip_gated_with(&runner, no_tty, true, false, defaults));
        assert!(!skip_gated_with(&runner, no_tty, true, false, |_| false), "the rollout key turned off");
        assert!(!skip_gated_with(&runner, no_tty, false, false, defaults), "no SDK URL");
        assert!(!skip_gated_with(&runner, no_tty, true, true, defaults), "a terminal session");
        assert!(!skip_gated_with(&nested, no_tty, true, false, defaults), "started by another Claude Code");
        assert!(!skip_gated_with(&cloud, no_tty, true, false, defaults), "the cloud's key is off by default");
        assert!(skip_gated_with(&cloud, no_tty, true, false, |_| true));
        assert!(!skip_gated_with(&laptop, no_tty, true, false, |_| true));
    }
}
