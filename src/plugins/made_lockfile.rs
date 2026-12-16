use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use super::npm_lock_plan::{self as lock_plan, js_string, package_name, version_spec};

const LOCKFILE: &str = "package-lock.json";
const MADE_READ_LIMIT: usize = 4096;
const LOCK_TIMEOUT: Duration = Duration::from_millis(60_000);
const CONFIG_TIMEOUT: Duration = Duration::from_millis(10_000);
const INSTALL_TIMEOUT: Duration = Duration::from_millis(60_000);
const NPM_REGISTRY: &str = "https://registry.npmjs.org/";
const BEFORE_ANY_RELEASE: &str = "1970-01-02T00:00:00.000Z";
pub(crate) const LOCAL_FAILURES: [&str; 5] = ["npm_failed", "not_installed", "install_unreadable", "install_differs", "own_settings"];
const LOCAL_RETRY_MS: i64 = 600_000;
const OTHER_RETRY_MS: i64 = 86_400_000;
const INSTALL_RETRY_MS: i64 = 600_000;
const STALE_SCRATCH_MS: u128 = 86_400_000;
const MEMBER_LIMIT: u64 = 33_554_432;
const SHEBANG_READ: usize = 256;
const CI_ARGS: [&str; 7] = ["ci", "--ignore-scripts", "--workspaces=false", "--no-audit", "--no-fund", "--fetch-retry-mintimeout=1000", "--fetch-retry-maxtimeout=5000"];
const LOCKFILES: [&str; 4] = ["bun.lock", "npm-shrinkwrap.json", "package-lock.json", "bun.lockb"];
const INSTALL_RECORD: &str = "node_modules/.package-lock.json";
const NODE_MODULES: &str = "node_modules/";
const SCRIPT_ALLOWED: [(&str, &str); 6] = [
    ("core-js", ">=2.6.12"),
    ("core-js-pure", ">=3.26.0"),
    ("esbuild", ">=0.18.20"),
    ("fsevents", ">=2.3.2"),
    ("protobufjs", ">=7.2.5"),
    ("sharp", ">=0.33.5"),
];
const PACKAGE_LISTS: [&str; 5] = ["devDependencies", "peerDependenciesMeta", "peerDependencies", "dependencies", "optionalDependencies"];
const COVERAGE_GATE: &str = "tengu_fluttering_starlight";
pub(crate) const LAUNCH_GATE: &str = "tengu_cozy_horizon";

static NOT_RESOLVED: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(r"\bcode (?:ETARGET|ENOVERSIONS|ERESOLVE|E404|EALLOW[A-Z]+|EUNSUPPORTEDPROTOCOL|ENOENT)\b").expect("valid regex")
});
static NO_VERSION: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"\bcode (?:ETARGET|ENOVERSIONS)\b").expect("valid regex"));
static DEFAULT_REGISTRY_LINE: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r"^[^=]+=(?:undefined|https://registry\.npmjs\.org/?)$").expect("valid regex"));
static UNSET_LINE: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"^[^=]+=(?:null|undefined|false|0|)$").expect("valid regex"));
static NODE_SHEBANG: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"^#!\s*/usr/bin/env node\s*$").expect("valid regex"));
static STRONG_HASH: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"^sha(?:256|384|512)-\S+$").expect("valid regex"));
static ODD_KEY: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"[. ](?:/|$)|[:~\\]").expect("valid regex"));
static NPM_ALIAS: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"(?i)^npm:(@?[^@]+)(?:@(.*))?$").expect("valid regex"));
static NPX_FLAG: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r"^(?:-[yqs]+|--yes(?:=true)?|--quiet|--silent|--prefer-(?:on|off)line)$").expect("valid regex"));

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Failure {
    Reason(&'static str),
    Unusable(String),
    Other(String),
}

impl Failure {
    pub(crate) fn reason(&self) -> &'static str {
        match self {
            Failure::Reason(reason) => reason,
            Failure::Unusable(_) => "lockfile_unusable",
            Failure::Other(_) => "install_unreadable",
        }
    }

    fn describe(&self) -> String {
        match self {
            Failure::Reason(reason) => (*reason).to_string(),
            Failure::Unusable(message) | Failure::Other(message) => message.clone(),
        }
    }
}

impl From<lock_plan::Refusal> for Failure {
    fn from(refusal: lock_plan::Refusal) -> Self {
        Failure::Unusable(refusal.0)
    }
}

impl From<std::io::Error> for Failure {
    fn from(error: std::io::Error) -> Self {
        Failure::Other(error.to_string())
    }
}

type Done<T> = std::result::Result<T, Failure>;

fn check(condition: bool, reason: &'static str) -> Done<()> {
    if condition { Ok(()) } else { Err(Failure::Reason(reason)) }
}

fn platform() -> (&'static str, &'static str) {
    (crate::platform::node_platform(), crate::platform::node_arch())
}

pub(crate) fn packages_root() -> PathBuf {
    crate::config::config_dir().join("plugins").join("packages")
}

pub(crate) fn folder_key(parts: &[&str]) -> String {
    let (os, arch) = platform();
    let joined = [os, arch].iter().chain(parts.iter()).copied().collect::<Vec<_>>().join("\0");
    let digest = Sha256::digest(joined.as_bytes());
    digest.iter().map(|byte| format!("{byte:02x}")).collect::<String>()[..20].to_string()
}

fn one_at_a_time(folder: &Path) -> Arc<Mutex<()>> {
    static LOCKS: LazyLock<Mutex<HashMap<PathBuf, Arc<Mutex<()>>>>> = LazyLock::new(Default::default);
    LOCKS.lock().unwrap_or_else(std::sync::PoisonError::into_inner).entry(folder.to_path_buf()).or_default().clone()
}

static TRIED_AT: LazyLock<Mutex<HashMap<PathBuf, i64>>> = LazyLock::new(Default::default);

use crate::util::now_ms_i64 as now_ms;

fn folder_state(base: &Path, target: &Path) -> &'static str {
    let Ok(relative) = target.strip_prefix(base) else { return "refused" };
    let mut at = base.to_path_buf();
    for part in relative.components() {
        at.push(part);
        match std::fs::symlink_metadata(&at) {
            Err(error) if matches!(crate::platform::errno(&error), Some(libc::ENOENT | libc::ENOTDIR)) => return "absent",
            Err(_) => return "refused",
            Ok(meta) if meta.file_type().is_symlink() => return "refused",
            Ok(meta) if !meta.is_dir() => return "not-a-directory",
            Ok(_) => {}
        }
    }
    match (crate::platform::canonicalize(base), crate::platform::canonicalize(target)) {
        (Ok(base), Ok(target)) if target.starts_with(&base) => "ok",
        _ => "refused",
    }
}

fn read_member(folder: &Path, name: &str, limit: Option<usize>) -> Done<String> {
    use std::io::Read;
    use crate::platform::OpenOptionsExt;
    let path = folder.join(name);
    match std::fs::metadata(&path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Err(Failure::Unusable(format!("its {name} is missing, or not named in lowercase"))),
        Err(error) => return Err(error.into()),
        Ok(meta) if !meta.is_file() => return Err(Failure::Unusable(format!("its {name} is not a regular file"))),
        Ok(_) => {}
    }
    let mut file = std::fs::OpenOptions::new().read(true).custom_flags(crate::platform::O_NOFOLLOW).open(&path)?;
    let meta = file.metadata()?;
    if !meta.is_file() || limit.is_none() && meta.len() > MEMBER_LIMIT {
        return Err(Failure::Unusable(format!("its {name} is not a regular file of at most 32 MB")));
    }
    let mut bytes = Vec::new();
    match limit {
        Some(limit) => {
            file.take(limit as u64).read_to_end(&mut bytes)?;
        }
        None => {
            file.read_to_end(&mut bytes)?;
        }
    }
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

fn object_or(text: &str, reason: &'static str) -> Done<Map<String, Value>> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    match serde_json::from_str::<Value>(text) {
        Ok(Value::Object(map)) => Ok(map),
        Ok(_) => Err(Failure::Reason(reason)),
        Err(error) => Err(Failure::Other(error.to_string())),
    }
}

fn scratch_sibling(folder: &Path) -> PathBuf {
    let tag = &uuid::Uuid::new_v4().simple().to_string()[..8];
    let mut name = folder.as_os_str().to_os_string();
    name.push(format!(".tmp~{tag}"));
    PathBuf::from(name)
}

fn clear_stale_scratch(folder: &Path) {
    let (Some(parent), Some(name)) = (folder.parent(), folder.file_name().and_then(|name| name.to_str())) else { return };
    let Ok(entries) = std::fs::read_dir(parent) else { return };
    let prefix = format!("{name}.tmp~");
    for entry in entries.flatten() {
        let file_name = entry.file_name().to_string_lossy().into_owned();
        let Some(tag) = file_name.strip_prefix(&prefix) else { continue };
        if tag.len() != 8 || !tag.bytes().all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)) {
            continue;
        }
        let path = entry.path();
        let Ok(meta) = std::fs::symlink_metadata(&path) else { continue };
        let old = meta.modified().ok().and_then(|time| time.elapsed().ok()).is_some_and(|age| age.as_millis() >= STALE_SCRATCH_MS);
        if !old {
            continue;
        }
        if meta.is_dir() {
            let _ = std::fs::remove_dir_all(&path);
        } else {
            let _ = std::fs::remove_file(&path);
        }
    }
}

pub(crate) struct Run {
    pub(crate) code: Option<i32>,
    pub(crate) stdout: String,
    pub(crate) stderr: String,
}

fn coverage_on() -> bool {
    crate::flags::on(COVERAGE_GATE)
}

pub(crate) fn npm_args(work: &Path, args: &[String], coverage: bool) -> Vec<String> {
    let mut out = vec![format!("--git={}", work.join("git-is-disabled").display())];
    if coverage {
        out.push(format!("--script-shell={}", work.join("scripts-are-disabled").display()));
        out.push("--allow-git=none".into());
    }
    let tail = ["--workspaces=false".to_string(), format!("--cache={}", work.join("npm-cache").display())];
    out.extend(args.iter().chain(tail.iter()).map(|arg| arg.replace('"', "%22")));
    out
}

pub(crate) fn lock_args(before: &str, tag: &str) -> Vec<String> {
    [
        "install", "--package-lock-only", "--package-lock=true", "--save=true", "--dry-run=false", "--global=false", "--location=project",
        "--loglevel=error", "--lockfile-version=3", "--omit-lockfile-registry-resolved=false", "--install-strategy=hoisted", "--ignore-scripts",
        "--no-audit", "--no-fund", "--fetch-retry-mintimeout=1000", "--fetch-retry-maxtimeout=3000", "--allow-remote=none", "--allow-file=none",
        "--allow-directory=none",
    ]
    .iter()
    .map(|arg| arg.to_string())
    .chain([format!("--before={before}"), format!("--tag=none-{tag}")])
    .collect()
}

fn npm(work: &Path, args: &[String], timeout: Duration) -> Run {
    let mut command = crate::platform::command("npm");
    command.args(npm_args(work, args, coverage_on())).current_dir(work).env("npm_config_ignore_scripts", "true");
    for (_, source) in crate::config::settings_sources() {
        for key in source.get("env").and_then(Value::as_object).into_iter().flat_map(|env| env.keys()) {
            match crate::config::launch_env_os(key) {
                Some(value) => command.env(key, value),
                None => command.env_remove(key),
            };
        }
    }
    match super::package_command(&mut command, timeout) {
        Ok(output) => Run {
            code: output.status.code(),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        },
        Err(error) => Run { code: None, stdout: String::new(), stderr: error },
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct NpmSettings {
    pub(crate) registry: String,
    pub(crate) own_registry: bool,
    pub(crate) own_scope_registry: bool,
    pub(crate) own_limit: bool,
}

pub(crate) fn npm_settings_keys(package: &str) -> Vec<String> {
    let mut keys = vec!["registry".to_string()];
    if package.starts_with('@') {
        keys.push(format!("{}:registry", package.split('/').next().unwrap_or(package)));
    }
    keys.extend(["before", "min-release-age", "min-release-age-exclude", "offline"].map(String::from));
    keys
}

pub(crate) fn npm_settings(package: &str, succeeded: bool, stdout: &str) -> Option<NpmSettings> {
    let keys = npm_settings_keys(package);
    let registries = if package.starts_with('@') { 2 } else { 1 };
    let lines: Vec<&str> = regex::Regex::new(r"\r?\n").expect("valid regex").split(stdout.trim()).collect();
    if !succeeded || lines.len() != keys.len() {
        return None;
    }
    let own: Vec<bool> = lines[..registries].iter().map(|line| !DEFAULT_REGISTRY_LINE.is_match(line)).collect();
    let own_scope = own.get(1).copied().unwrap_or(false);
    Some(NpmSettings {
        registry: lines[0].chars().skip(9).collect(),
        own_registry: own[0] || own_scope,
        own_scope_registry: own_scope,
        own_limit: !lines[registries..].iter().all(|line| UNSET_LINE.is_match(line)),
    })
}

pub(crate) fn lock_failure(stderr: &str, name: &str, version: &str) -> &'static str {
    if stderr.contains(&format!("found for {name}@{version} ")) || format!("{stderr}\n").contains(&format!("available for {name}\n")) {
        "no_version_at_time"
    } else if NOT_RESOLVED.is_match(stderr) {
        "not_resolved"
    } else {
        "npm_failed"
    }
}

pub(crate) fn rewrite_links(lockfile: &mut Value, registry: &str) -> Done<()> {
    let base = reqwest::Url::parse(registry).map_err(|error| Failure::Other(error.to_string()))?;
    let path = base.path();
    let prefix = format!("{}{}", base.origin().ascii_serialization(), if path.ends_with('/') { path.to_string() } else { format!("{path}/") });
    let Some(packages) = lockfile.get_mut("packages").and_then(Value::as_object_mut) else { return Err(Failure::Reason("npm_failed")) };
    for entry in packages.values_mut().filter_map(Value::as_object_mut) {
        if entry.contains_key("hasShrinkwrap") {
            return Err(Failure::Reason("shrinkwrap"));
        }
        let link = js_string(entry.get("resolved"));
        let Some(href) = reqwest::Url::parse(&link).ok().map(|url| url.to_string()) else { continue };
        if let Some(rest) = href.strip_prefix(&prefix) {
            entry.insert("resolved".into(), Value::String(format!("{NPM_REGISTRY}{rest}")));
        }
    }
    Ok(())
}

#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct Made {
    pub(crate) made_for: Option<String>,
    pub(crate) failed: Option<MadeFailure>,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct MadeFailure {
    pub(crate) time: String,
    pub(crate) at: f64,
    pub(crate) reason: String,
}

impl Made {
    pub(crate) fn parse(text: &str) -> Made {
        let Ok(Value::Object(map)) = serde_json::from_str::<Value>(text) else { return Made::default() };
        let made_for = match map.get("madeFor") {
            None => None,
            Some(Value::String(text)) => Some(text.clone()),
            Some(_) => return Made::default(),
        };
        let failed = match map.get("failed") {
            None => None,
            Some(Value::Object(failed)) => match (failed.get("time"), failed.get("at").and_then(Value::as_f64), failed.get("reason")) {
                (Some(Value::String(time)), Some(at), Some(Value::String(reason))) if at.is_finite() => {
                    Some(MadeFailure { time: time.clone(), at, reason: reason.clone() })
                }
                _ => return Made::default(),
            },
            Some(_) => return Made::default(),
        };
        Made { made_for, failed }
    }

    pub(crate) fn to_json(&self) -> String {
        let mut map = Map::new();
        if let Some(made_for) = &self.made_for {
            map.insert("madeFor".into(), json!(made_for));
        }
        if let Some(failed) = &self.failed {
            let at = if failed.at.fract() == 0.0 && failed.at.abs() < 9.0e15 { json!(failed.at as i64) } else { json!(failed.at) };
            map.insert("failed".into(), json!({"time": failed.time, "at": at, "reason": failed.reason}));
        }
        Value::Object(map).to_string()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Next {
    Make,
    Keep(&'static str),
}

pub(crate) fn next_step(made: &Made, time: Option<&str>, is_time_checked: bool, now: i64, offline: bool) -> Next {
    let Some(time) = time else { return Next::Keep("no_time") };
    if made.made_for.is_some() && !(is_time_checked && made.made_for.as_deref() != Some(time)) {
        return Next::Keep("no_time");
    }
    if offline {
        return Next::Keep("not_installed");
    }
    if let Some(failed) = &made.failed {
        let since = now as f64 - failed.at;
        let window = if LOCAL_FAILURES.contains(&failed.reason.as_str()) { LOCAL_RETRY_MS } else { OTHER_RETRY_MS } as f64;
        if failed.time == time && since >= 0.0 && since < window {
            return Next::Keep(known_reason(&failed.reason));
        }
    }
    Next::Make
}

fn known_reason(reason: &str) -> &'static str {
    const KNOWN: [&str; 24] = [
        "lockfile_coverage_off", "install_unreadable", "no_time", "not_installed", "npm_failed", "own_settings", "registry_without_dates",
        "no_version_at_time", "not_resolved", "shrinkwrap", "not_pinned", "other_lockfile", "lockfile_unusable", "not_a_dependency",
        "install_script", "not_from_registry", "weak_hash", "shared_hash", "install_differs", "other_dependency", "no_program", "no_shebang",
        "not_a_node_program", "other_node_shebang",
    ];
    KNOWN.iter().find(|known| **known == reason).copied().unwrap_or("install_unreadable")
}

pub(super) fn directory_access_allowed() -> bool {
    let managed_off = crate::managed_settings::resolve()
        .as_ref()
        .and_then(|policy| policy.get("disablePluginDirectory").cloned())
        .is_some_and(|value| value != Value::Bool(false));
    crate::policy_limits::allowed("allow_plugin_directory_search")
        && !crate::org_state::hybrid_organization()
        && !managed_off
        && super::install_policy::source_allowed(&json!({"source": "pluginDirectory"}))
}

pub(crate) struct Request<'a> {
    pub(crate) plugin_source: &'a str,
    pub(crate) name: &'a str,
    pub(crate) version: &'a str,
    pub(crate) time: Option<&'a str>,
    pub(crate) is_time_checked: bool,
}

pub(crate) fn install_program_from_made_lockfile(request: &Request) -> Done<PathBuf> {
    let folder = packages_root().join(folder_key(&[request.plugin_source, request.name, request.version]));
    let lock = one_at_a_time(&folder);
    let _held = lock.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if !coverage_on() {
        return Err(Failure::Reason("lockfile_coverage_off"));
    }
    std::fs::create_dir_all(&folder)?;
    let root = packages_root();
    if folder_state(root.parent().unwrap_or(&root), &folder) != "ok" {
        return Err(Failure::Reason("install_unreadable"));
    }
    let record = folder.join("made.json");
    let text = read_capped(&record, MADE_READ_LIMIT);
    let made = Made::parse(&text);
    let mut kept = made.clone();
    let mut reason = "no_time";
    let needs_time = request.time.is_some() && (made.made_for.is_none() || request.is_time_checked && request.time != made.made_for.as_deref());
    if needs_time {
        let offline = crate::config::essential_traffic_only() || !directory_access_allowed();
        match next_step(&made, request.time, request.is_time_checked, now_ms(), offline) {
            Next::Keep(why) => reason = why,
            Next::Make => {
                let time = request.time.unwrap_or_default();
                match make_and_install(&folder, request.name, request.version, time) {
                    Ok(program) => {
                        let _ = crate::claudeai_plugins::write_atomic(&record, Made { made_for: Some(time.to_string()), failed: None }.to_json().as_bytes(), None);
                        return Ok(program);
                    }
                    Err(failure) => {
                        crate::skills::debug_log_at("DEBUG", &format!("Could not lock {}@{} at {time}: {}", request.name, request.version, failure.describe()));
                        reason = failure.reason();
                        kept = Made { made_for: made.made_for.clone(), failed: Some(MadeFailure { time: time.to_string(), at: now_ms() as f64, reason: reason.to_string() }) };
                    }
                }
            }
        }
    }
    let _ = crate::claudeai_plugins::write_atomic(&record, kept.to_json().as_bytes(), None);
    if made.made_for.is_none() {
        return Err(Failure::Reason(reason));
    }
    install_locked_program(&folder, request.name, request.version).map_err(|failure| Failure::Reason(failure.reason()))
}

fn read_capped(path: &Path, limit: usize) -> String {
    use std::io::Read;
    let Ok(file) = std::fs::File::open(path) else { return String::new() };
    let mut bytes = Vec::new();
    let _ = file.take(limit as u64).read_to_end(&mut bytes);
    String::from_utf8_lossy(&bytes).into_owned()
}

fn make_and_install(folder: &Path, name: &str, version: &str, time: &str) -> Done<PathBuf> {
    clear_stale_scratch(folder);
    let work = scratch_sibling(folder);
    std::fs::create_dir(&work)?;
    let outcome = (|| -> Done<PathBuf> {
        let package = json!({"name": "made-lockfile", "dependencies": {name: version}}).to_string();
        {
            use std::io::Write;
            std::fs::OpenOptions::new().write(true).create_new(true).open(work.join("package.json"))?.write_all(package.as_bytes())?;
        }
        let keys = npm_settings_keys(name);
        let config: Vec<String> = ["config".to_string(), "get".to_string()].into_iter().chain(keys).collect();
        let run = npm(&work, &config, CONFIG_TIMEOUT);
        let Some(settings) = npm_settings(name, run.code == Some(0), &run.stdout) else { return Err(Failure::Reason("npm_failed")) };
        if settings.own_limit || settings.own_scope_registry {
            return Err(Failure::Reason("own_settings"));
        }
        let tag = || uuid::Uuid::new_v4().simple().to_string()[..16].to_string();
        let probe = settings.own_registry.then(|| npm(&work, &lock_args(BEFORE_ANY_RELEASE, &tag()), LOCK_TIMEOUT));
        if probe.as_ref().is_some_and(|probe| probe.code == Some(0)) {
            return Err(Failure::Reason("registry_without_dates"));
        }
        let run = match probe {
            Some(probe) if !NO_VERSION.is_match(&probe.stderr) => probe,
            _ => npm(&work, &lock_args(time, &tag()), LOCK_TIMEOUT),
        };
        if run.code != Some(0) {
            let shown: String = crate::redact_secrets::redact_str(&run.stderr).chars().take(500).collect();
            crate::skills::debug_log_at("DEBUG", &shown);
            return Err(Failure::Reason(lock_failure(&run.stderr, name, version)));
        }
        let text = read_member(&work, LOCKFILE, None)?;
        let mut lockfile: Value = serde_json::from_str(text.strip_prefix('\u{feff}').unwrap_or(&text)).map_err(|error| Failure::Other(error.to_string()))?;
        if !lockfile.is_object() || !lockfile.get("packages").is_some_and(Value::is_object) {
            return Err(Failure::Reason("npm_failed"));
        }
        rewrite_links(&mut lockfile, &settings.registry)?;
        let written = lockfile.to_string();
        std::fs::write(work.join(LOCKFILE), &written)?;
        let program = install_locked_program(&work, name, version)?;
        crate::claudeai_plugins::write_atomic(&folder.join("package.json"), package.as_bytes(), None)?;
        crate::claudeai_plugins::write_atomic(&folder.join(LOCKFILE), written.as_bytes(), None)?;
        Ok(program)
    })();
    let _ = std::fs::remove_dir_all(&work);
    outcome
}

#[derive(Debug, Clone)]
pub(crate) struct Locked {
    pub(crate) folder: String,
    pub(crate) entries: Vec<(String, Map<String, Value>)>,
    pub(crate) install_record: &'static str,
    pub(crate) package_json: String,
    pub(crate) lockfile_name: &'static str,
    pub(crate) lockfile: String,
}

fn leavable(entry: &Map<String, Value>) -> bool {
    ["optional", "dev", "devOptional", "peer"].iter().any(|flag| entry.get(*flag) == Some(&Value::Bool(true)))
}

fn last_segment(text: &str) -> &str {
    text.rsplit('/').next().unwrap_or(text)
}

fn key_name(key: &str) -> &str {
    key.rfind(NODE_MODULES).map_or(key, |at| &key[at + NODE_MODULES.len()..])
}

fn entry_name(key: &str, entry: &Map<String, Value>) -> String {
    entry.get("name").map_or_else(|| key_name(key).to_string(), |name| js_string(Some(name)))
}

fn fold(text: &str) -> String {
    text.chars().filter(|c| !matches!(*c as u32, 0x200c..=0x200f | 0x202a..=0x202e | 0x206a..=0x206f | 0xfeff)).collect::<String>().to_uppercase().to_lowercase()
}

fn is_node_modules(segment: &str) -> bool {
    fold(segment).trim_end_matches(['.', ' ']) == "node_modules"
}

fn script_allowed(key: &str, entry: &Map<String, Value>, raw: &Map<String, Value>, packages: &Map<String, Value>) -> bool {
    let name = entry_name(key, entry);
    let Some((_, minimum)) = SCRIPT_ALLOWED.iter().find(|(known, _)| *known == name) else { return false };
    let path = format!("{key}/");
    let parts: Vec<&str> = path.split(NODE_MODULES).collect();
    format!("/{key}").ends_with(&format!("/{NODE_MODULES}{name}"))
        && lock_plan::satisfies(&js_string(entry.get("version")), minimum)
        && raw.get("optionalDependencies").and_then(Value::as_object).map_or(true, |optional| {
            optional.keys().all(|dependency| {
                (0..parts.len()).any(|depth| {
                    let mut path: Vec<&str> = parts[..=depth].to_vec();
                    path.push(dependency);
                    packages.contains_key(&path.join(NODE_MODULES))
                })
            })
        })
}

pub(crate) fn check_lockfile(dir: &Path, name: &str, version: &str) -> Done<Locked> {
    let present: Vec<String> = std::fs::read_dir(dir)?.flatten().map(|entry| fold(&entry.file_name().to_string_lossy())).collect();
    let lockfile_name = LOCKFILES.iter().copied().find(|file| present.iter().any(|name| name == file)).unwrap_or("");
    check(["npm-shrinkwrap.json", "package-lock.json"].iter().any(|file| present.iter().any(|name| name == file)), "not_pinned")?;
    check(matches!(lockfile_name, "npm-shrinkwrap.json" | "package-lock.json"), "other_lockfile")?;
    let lockfile = read_member(dir, lockfile_name, None)?;
    let raw = object_or(&lockfile, "lockfile_unusable")?;
    let raw_packages = raw.get("packages").and_then(Value::as_object).cloned();
    let folder = format!("{NODE_MODULES}{name}");
    check(
        raw_packages.as_ref().and_then(|packages| packages.get(&folder)).and_then(Value::as_object).is_some_and(|entry| entry.get("version").and_then(Value::as_str) == Some(version)),
        "not_pinned",
    )?;
    check(coverage_on(), "lockfile_coverage_off")?;
    let raw_packages = raw_packages.unwrap_or_default();
    let package_json = read_member(dir, "package.json", None)?;
    let plan = lock_plan::plan(&package_json, &lockfile, lockfile_name, None, true)?;
    let planned = plan.lockfile.get("packages").and_then(Value::as_object).cloned();
    check(planned.is_some(), "lockfile_unusable")?;
    let planned = planned.unwrap_or_default();
    check(plan.package_json.pointer(&format!("/dependencies/{}", name.replace('~', "~0").replace('/', "~1"))).and_then(Value::as_str) == Some(version), "not_a_dependency")?;
    let mut entries = Vec::new();
    let mut hashes: Vec<(String, String)> = Vec::new();
    for (key, entry) in &planned {
        if key.is_empty() {
            continue;
        }
        let raw_entry = raw_packages.get(key).and_then(Value::as_object);
        let (Some(entry), Some(raw_entry)) = (entry.as_object(), raw_entry) else { return Err(Failure::Reason("lockfile_unusable")) };
        let package = entry_name(key, entry);
        check(
            raw_entry.get("hasInstallScript") != Some(&Value::Bool(true))
                || leavable(entry) && entry.get("peer") != Some(&Value::Bool(true))
                || *key != folder && script_allowed(key, entry, raw_entry, &planned),
            "install_script",
        )?;
        check(!is_node_modules(last_segment(key_name(key))), "lockfile_unusable")?;
        check(!ODD_KEY.is_match(key), "lockfile_unusable")?;
        check(*key != folder || package == name && !leavable(entry), "not_a_dependency")?;
        let version_text = js_string(entry.get("version"));
        let expected = format!("https://registry.npmjs.org/{package}/-/{}-{version_text}.tgz", last_segment(&package));
        check(entry.get("resolved").and_then(Value::as_str) == Some(expected.as_str()), "not_from_registry")?;
        let integrity = js_string(entry.get("integrity"));
        check(STRONG_HASH.is_match(&integrity), "weak_hash")?;
        let resolved = js_string(entry.get("resolved"));
        check(hashes.iter().find(|(hash, _)| *hash == integrity).is_none_or(|(_, link)| *link == resolved), "shared_hash")?;
        hashes.retain(|(hash, _)| *hash != integrity);
        hashes.push((integrity, resolved));
        entries.push((key.clone(), entry.clone()));
    }
    Ok(Locked {
        folder,
        entries,
        install_record: INSTALL_RECORD,
        package_json,
        lockfile_name,
        lockfile,
    })
}

fn packages_folder(locked: &Locked) -> Done<PathBuf> {
    let root = packages_root();
    let folder = root.join(folder_key(&[&locked.package_json, locked.lockfile_name, &locked.lockfile]));
    let lock = one_at_a_time(&folder);
    let _held = lock.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    std::fs::create_dir_all(&folder)?;
    if folder_state(root.parent().unwrap_or(&root), &folder) != "ok" {
        return Err(Failure::Other("the packages folder is not a plain folder".into()));
    }
    crate::claudeai_plugins::write_atomic(&folder.join("package.json"), locked.package_json.as_bytes(), None)?;
    crate::claudeai_plugins::write_atomic(&folder.join(locked.lockfile_name), locked.lockfile.as_bytes(), None)?;
    let real = crate::platform::canonicalize(&folder)?;
    let tried = TRIED_AT.lock().unwrap_or_else(std::sync::PoisonError::into_inner).get(&folder).copied().unwrap_or(0);
    if folder.join("node_modules").is_dir() || crate::config::essential_traffic_only() || !directory_access_allowed() || now_ms() - tried < INSTALL_RETRY_MS {
        return Ok(real);
    }
    clear_stale_scratch(&folder);
    let error = install_for_launch(&folder, &real);
    TRIED_AT.lock().unwrap_or_else(std::sync::PoisonError::into_inner).insert(folder.clone(), now_ms());
    if let Some(error) = error {
        crate::skills::debug_log_at("WARN", &error);
    }
    Ok(real)
}

fn install_scratch(folder: &Path) -> PathBuf {
    let text = std::path::absolute(folder).unwrap_or_else(|_| folder.to_path_buf()).to_string_lossy().into_owned();
    let base = regex::Regex::new(r"\.tmp~[0-9a-f]{8}$").expect("valid regex").replace(&text, "").into_owned();
    scratch_sibling(Path::new(&base))
}

fn install_for_launch(folder: &Path, in_place_at: &Path) -> Option<String> {
    let names: Vec<String> = match std::fs::read_dir(folder) {
        Ok(entries) => entries.flatten().map(|entry| fold(&entry.file_name().to_string_lossy())).collect(),
        Err(_) => return None,
    };
    if !names.iter().any(|name| name == "package.json") {
        return None;
    }
    let lockfile = LOCKFILES.iter().copied().find(|file| names.iter().any(|name| name == file));
    let lockfile = match lockfile {
        Some(file @ ("npm-shrinkwrap.json" | "package-lock.json")) => file,
        // A bun lockfile never reaches here: `K` refused it as `other_lockfile`.
        Some(_) => return None,
        None if names.iter().any(|name| name == "yarn.lock" || name == "pnpm-lock.yaml") => {
            return Some("Skipped: yarn/pnpm lockfiles are not supported (resolution-time hooks bypass --ignore-scripts). Use bun or npm.".into());
        }
        None => return None,
    };
    crate::skills::debug_log_at("DEBUG", &format!("Installing plugin dependencies: npm {} for {}", CI_ARGS.join(" "), folder.display()));
    let work = install_scratch(folder);
    let failed = |error: String| Some(format!("Plugin dependency install failed (npm): {}", crate::redact_secrets::redact_str(&error)).chars().take(500).collect::<String>());
    if let Err(error) = std::fs::create_dir(&work) {
        return failed(error.to_string());
    }
    let outcome = (|| -> std::result::Result<Option<String>, Failure> {
        let package_json = read_member(folder, "package.json", None)?;
        let text = read_member(folder, lockfile, None)?;
        {
            use std::io::Write;
            std::fs::OpenOptions::new().write(true).create_new(true).open(work.join("package.json"))?.write_all(b"{}")?;
        }
        let plan = lock_plan::plan(&package_json, &text, lockfile, None, coverage_on())?;
        if let Some(note) = &plan.left_out_note {
            crate::skills::debug_log_at("DEBUG", &format!("Plugin dependency plan for {}: {note}", folder.display()));
        }
        if plan.package_count == 0 {
            return Ok(None);
        }
        if let Some(unmet) = &plan.unmet_dependency {
            if std::fs::symlink_metadata(folder.join("node_modules")).is_ok_and(|meta| meta.is_dir() || meta.file_type().is_symlink()) {
                return Ok(Some(format!("Kept this plugin's own node_modules and installed nothing: its {lockfile} has no entry that fits {unmet}; regenerate the lockfile.")));
            }
        }
        crate::claudeai_plugins::write_atomic(&work.join("package.json"), plan.package_json.to_string().as_bytes(), None)?;
        {
            use std::io::Write;
            std::fs::OpenOptions::new().write(true).create_new(true).open(work.join(LOCKFILE))?.write_all(plan.lockfile.to_string().as_bytes())?;
        }
        let args: Vec<String> = CI_ARGS.iter().map(|arg| arg.to_string()).chain(["--omit=dev".to_string(), "--install-strategy=hoisted".to_string(), format!("--cache={}", work.join("npm-cache").display())]).collect();
        let run = npm(&work, &args, INSTALL_TIMEOUT);
        if run.code == Some(0) {
            move_into_place(&work, folder, in_place_at)?;
            crate::skills::debug_log_at("DEBUG", &format!("Plugin dependency install succeeded (npm) in {}", folder.display()));
            return Ok(None);
        }
        let output = [run.stderr.as_str(), run.stdout.as_str()].into_iter().find(|text| !text.is_empty()).unwrap_or("no output").to_string();
        Ok(failed(output))
    })();
    let _ = std::fs::remove_dir_all(&work);
    match outcome {
        Ok(result) => result,
        Err(Failure::Unusable(message)) => Some(format!("Skipped installing this plugin's dependencies: {message}.")),
        Err(other) => failed(other.describe()),
    }
}

fn move_into_place(work: &Path, folder: &Path, in_place_at: &Path) -> Done<()> {
    const MOVED: &str = "the plugin's folder was moved or replaced by a link during the install, so the packages were not added";
    let same = std::fs::symlink_metadata(folder).is_ok_and(|meta| meta.is_dir()) && crate::platform::canonicalize(folder).ok().as_deref() == Some(in_place_at);
    if !same {
        return Err(Failure::Other(MOVED.into()));
    }
    let made = work.join("node_modules");
    if !made.exists() {
        return Err(Failure::Other("the package manager finished but wrote no node_modules".into()));
    }
    let target = in_place_at.join("node_modules");
    if std::fs::symlink_metadata(&target).is_ok() {
        let _ = std::fs::remove_dir_all(&target);
    }
    std::fs::rename(&made, &target)?;
    Ok(())
}

fn check_install(dir: &Path, locked: &Locked) -> Done<()> {
    check(folder_state(dir, &dir.join("node_modules")) == "ok", "not_installed")?;
    let record = object_or(&read_member(dir, locked.install_record, None)?, "install_unreadable")?;
    let Some(installed) = record.get("packages").and_then(Value::as_object) else { return Err(Failure::Reason("install_unreadable")) };
    check(installed.keys().all(|key| locked.entries.iter().any(|(entry, _)| entry == key)), "install_differs")?;
    for (key, entry) in &locked.entries {
        let fine = match installed.get(key).and_then(Value::as_object) {
            Some(found) => found.get("version") == entry.get("version") && found.get("integrity") == entry.get("integrity"),
            None => leavable(entry),
        };
        check(fine, "install_differs")?;
    }
    Ok(())
}

fn inside_path(base: &Path, relative: &str) -> Option<PathBuf> {
    if crate::platform::is_absolute(relative) {
        return None;
    }
    let base = std::path::absolute(base).ok()?;
    let mut joined = base.clone();
    for part in Path::new(relative).components() {
        match part {
            std::path::Component::ParentDir => {
                joined.pop();
            }
            std::path::Component::Normal(part) => joined.push(part),
            _ => {}
        }
    }
    joined.starts_with(&base).then_some(joined)
}

fn program(dir: &Path, folder: &str, name: &str, version: &str) -> Done<PathBuf> {
    let package_dir = dir.join(folder);
    check(folder_state(dir, &package_dir) == "ok", "install_differs")?;
    let package = object_or(&read_member(&package_dir, "package.json", None)?, "install_unreadable")?;
    check(package.get("name").and_then(Value::as_str) == Some(name) && package.get("version").and_then(Value::as_str) == Some(version), "install_differs")?;
    let bins: Vec<(String, Option<PathBuf>)> = match package.get("bin") {
        Some(Value::Object(map)) => map.iter().map(|(command, path)| (command.clone(), path.as_str().and_then(|path| inside_path(&package_dir, path)))).collect(),
        other => vec![("only".into(), other.and_then(Value::as_str).and_then(|path| inside_path(&package_dir, path)))],
    };
    let mut distinct: Vec<&Option<PathBuf>> = Vec::new();
    for (_, path) in &bins {
        if !distinct.contains(&path) {
            distinct.push(path);
        }
    }
    let chosen = if distinct.len() == 1 {
        distinct[0].clone()
    } else {
        bins.iter().find(|(command, _)| command == last_segment(name)).and_then(|(_, path)| path.clone())
    };
    let package_abs = std::path::absolute(&package_dir).unwrap_or(package_dir.clone());
    let chosen = chosen.filter(|path| {
        let rest = path.strip_prefix(&package_abs).map(Path::to_path_buf).unwrap_or_default();
        !rest.components().any(|part| is_node_modules(&part.as_os_str().to_string_lossy()))
            && path.parent().is_some_and(|parent| folder_state(&package_abs, parent) == "ok")
    });
    let Some(chosen) = chosen else { return Err(Failure::Reason("no_program")) };
    let start = match (chosen.parent(), chosen.file_name()) {
        (Some(parent), Some(file)) => read_member(parent, &file.to_string_lossy(), Some(SHEBANG_READ)).ok(),
        _ => None,
    };
    let Some(start) = start else { return Err(Failure::Reason("no_program")) };
    let first = start.split('\n').next().unwrap_or("");
    check(first.starts_with("#!"), "no_shebang")?;
    check(first.contains("node"), "not_a_node_program")?;
    check(NODE_SHEBANG.is_match(first), "other_node_shebang")?;
    Ok(chosen)
}

fn fits_range(version: &str, range: &str) -> bool {
    !lock_plan::valid_range(range) || range == "*" || lock_plan::satisfies(version, range)
}

fn check_dependencies(dir: &Path, locked: &Locked) -> Done<()> {
    let by_key: HashMap<String, &(String, Map<String, Value>)> = locked.entries.iter().map(|entry| (fold(&entry.0), entry)).collect();
    check(by_key.len() == locked.entries.len(), "other_dependency")?;
    let mut visit: Vec<(String, String)> = vec![(locked.folder.clone(), key_name(&locked.folder).to_string())];
    let mut index = 0;
    while index < visit.len() {
        let (folder, meant) = visit[index].clone();
        index += 1;
        let package = object_or(&read_member(&dir.join(&folder), "package.json", None)?, "install_unreadable")?;
        check(
            [package.get("bundleDependencies"), package.get("bundledDependencies")].iter().all(|list| match list {
                None | Some(Value::Null) | Some(Value::Bool(false)) => true,
                Some(Value::String(text)) => text.is_empty(),
                Some(Value::Number(number)) => number.as_f64() == Some(0.0),
                Some(Value::Array(items)) => items.is_empty(),
                Some(_) => false,
            }),
            "other_dependency",
        )?;
        let parts: Vec<String> = format!("{folder}/").split(NODE_MODULES).map(str::to_string).collect();
        let mut wanted: Vec<(String, String, String)> = Vec::new();
        let mut want = |name: String, meant: String, versions: String| match wanted.iter_mut().find(|(known, _, _)| *known == name) {
            Some(slot) => *slot = (name, meant, versions),
            None => wanted.push((name, meant, versions)),
        };
        want(key_name(&folder).to_string(), meant.clone(), "*".into());
        want(meant.clone(), meant.clone(), "*".into());
        for list in PACKAGE_LISTS {
            let Some(entries) = package.get(list).and_then(Value::as_object) else { continue };
            for (name, spec) in entries {
                let spec = if list == "peerDependenciesMeta" { "*".to_string() } else { js_string(Some(spec)) };
                let alias = NPM_ALIAS.captures(&spec);
                let target = alias.as_ref().and_then(|captures| captures.get(1)).map(|m| m.as_str().to_string());
                let range = alias.as_ref().and_then(|captures| captures.get(2)).map_or("*", |m| m.as_str()).to_string();
                let dev = list == "devDependencies";
                let meant = target.clone().unwrap_or_else(|| if dev || version_spec(&spec) { name.clone() } else { String::new() });
                let versions = if dev || list.starts_with("peer") { "*".to_string() } else if target.is_some() { range } else { spec.clone() };
                want(name.clone(), meant, versions);
            }
        }
        for (name, meant, versions) in wanted {
            let mut nearest = true;
            for depth in (1..=parts.len()).rev() {
                let mut path: Vec<&str> = parts[..depth].iter().map(String::as_str).collect();
                path.push(&name);
                let Some((key, entry)) = by_key.get(&fold(&path.join(NODE_MODULES))).map(|pair| (&pair.0, &pair.1)) else { continue };
                let state = folder_state(dir, &dir.join(key));
                if state == "absent" {
                    continue;
                }
                check(state == "ok", "install_differs")?;
                check(key_name(key) == name && entry_name(key, entry) == meant && (!nearest || fits_range(&js_string(entry.get("version")), &versions)), "other_dependency")?;
                nearest = false;
                match visit.iter_mut().find(|(known, _)| known == key) {
                    Some(slot) => slot.1 = meant.clone(),
                    None => visit.push((key.clone(), meant.clone())),
                }
            }
        }
    }
    Ok(())
}

pub(crate) fn install_locked_program(dir: &Path, name: &str, version: &str) -> Done<PathBuf> {
    let locked = check_lockfile(dir, name, version)?;
    let folder = packages_folder(&locked)?;
    check_install(&folder, &locked)?;
    let program = program(&folder, &locked.folder, name, version)?;
    check_dependencies(&folder, &locked)?;
    Ok(program)
}

const SOFT_FAILURES: [&str; 3] = ["own_settings", "registry_without_dates", "lockfile_coverage_off"];

fn unsafe_reason(reason: &str) -> Option<&'static str> {
    Some(match reason {
        "install_script" => "one of them needs an install script",
        "no_version_at_time" => "the version it asks for was not on npm when the Anthropic Directory listed the plugin",
        "not_resolved" => "one of them is not from npm, or was not there when the Anthropic Directory listed the plugin",
        "shrinkwrap" => "one of them brings its own list of versions",
        "lockfile_unusable" => "one of them is bundled or not from npm",
        "not_from_registry" => "one of them comes from another registry, which your npm settings may name",
        _ => return None,
    })
}

pub(crate) fn launch_refusal(reason: &str) -> Option<String> {
    if SOFT_FAILURES.contains(&reason) {
        return None;
    }
    Some(if reason == "no_time" {
        "Not started: the Anthropic Directory hasn't said when it listed this plugin version. Update the plugin and check your connection.".to_string()
    } else if LOCAL_FAILURES.contains(&reason) {
        "Not started: this plugin's packages could not be installed. Check that npm works outside your project and that the Anthropic Directory is allowed, or delete plugins/packages in your Claude Code config folder.".to_string()
    } else {
        format!(
            "Not started: this plugin's packages can't be installed safely: {}. Update the plugin once its author has fixed it.",
            unsafe_reason(reason).unwrap_or("they failed a check")
        )
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct NpxPackage {
    pub(crate) at: usize,
    pub(crate) name: String,
    pub(crate) spec: String,
}

pub(crate) fn npx_package(args: &[String]) -> Option<NpxPackage> {
    let first = args.iter().position(|arg| !NPX_FLAG.is_match(arg))?;
    let at = if args[first] == "--" { first + 1 } else { first };
    let word = args.get(at).map(String::as_str).unwrap_or("");
    let name = match word.get(1..).and_then(|rest| rest.rfind('@')) {
        Some(index) => &word[..index + 1],
        None => word,
    };
    let spec = word.get(name.len() + 1..).unwrap_or("");
    (package_name(name) && (spec.is_empty() || version_spec(spec) || crate::updater::Version::parse(spec).is_some()))
        .then(|| NpxPackage { at, name: name.to_string(), spec: spec.to_string() })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Launch {
    Program { command: String, args: Vec<String> },
    Refused(String),
    AsDeclared(Option<&'static str>),
}

pub(crate) fn launch_from_made_lockfile(plugin_source: &str, args: &[String], time: Option<&str>, is_time_checked: bool, enforce: bool) -> Launch {
    let Some(package) = npx_package(args) else { return Launch::AsDeclared(None) };
    let Some(version) = crate::updater::Version::parse(&package.spec).map(|version| version.to_string()) else { return Launch::AsDeclared(None) };
    let request = Request { plugin_source, name: &package.name, version: &version, time, is_time_checked };
    match install_program_from_made_lockfile(&request) {
        Ok(program) => Launch::Program {
            command: "node".into(),
            args: std::iter::once(program.display().to_string()).chain(args[package.at + 1..].iter().cloned()).collect(),
        },
        Err(failure) => {
            let reason = failure.reason();
            match launch_refusal(reason).filter(|_| enforce) {
                Some(message) => Launch::Refused(message),
                None => Launch::AsDeclared(Some(reason)),
            }
        }
    }
}

pub(crate) fn launch_mode() -> String {
    crate::config::growthbook_feature(LAUNCH_GATE).and_then(|value| value.as_str().map(str::to_string)).unwrap_or_else(|| "off".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strings(list: &[&str]) -> Vec<String> {
        list.iter().map(|item| item.to_string()).collect()
    }

    #[test]
    fn the_lock_run_pins_the_time_and_keeps_npm_from_fetching_anything_else() {
        let args = lock_args("2026-01-02T03:04:05.000Z", "0011223344556677");
        assert_eq!(args.first().map(String::as_str), Some("install"));
        assert!(args.contains(&"--package-lock-only".to_string()));
        assert!(args.contains(&"--ignore-scripts".to_string()));
        assert!(args.contains(&"--allow-remote=none".to_string()));
        assert_eq!(&args[args.len() - 2..], ["--before=2026-01-02T03:04:05.000Z", "--tag=none-0011223344556677"]);
        assert_eq!(args.len(), 21);
        let at = |name: &str| Path::new("/w").join(name).display().to_string();
        let (git, shell, cache) = (format!("--git={}", at("git-is-disabled")), format!("--script-shell={}", at("scripts-are-disabled")), format!("--cache={}", at("npm-cache")));
        let wrapped = npm_args(Path::new("/w"), &strings(&["config", "get", "a\"b"]), true);
        assert_eq!(
            wrapped,
            strings(&[git.as_str(), shell.as_str(), "--allow-git=none", "config", "get", "a%22b", "--workspaces=false", cache.as_str()])
        );
        assert_eq!(npm_args(Path::new("/w"), &[], false), strings(&[git.as_str(), "--workspaces=false", cache.as_str()]));
    }

    #[test]
    fn npm_settings_tell_a_private_registry_and_release_limits_apart() {
        assert_eq!(npm_settings_keys("@acme/tool"), strings(&["registry", "@acme:registry", "before", "min-release-age", "min-release-age-exclude", "offline"]));
        let plain = "registry=https://registry.npmjs.org/\nbefore=null\nmin-release-age=undefined\nmin-release-age-exclude=\noffline=false\n";
        assert_eq!(
            npm_settings("tool", true, plain),
            Some(NpmSettings { registry: "https://registry.npmjs.org/".into(), own_registry: false, own_scope_registry: false, own_limit: false })
        );
        let scoped = "registry=https://registry.npmjs.org/\r\n@acme:registry=https://npm.acme.test/\r\nbefore=null\r\nmin-release-age=3\r\nmin-release-age-exclude=\r\noffline=false";
        let read = npm_settings("@acme/tool", true, scoped).unwrap();
        assert!(read.own_registry && read.own_scope_registry && read.own_limit);
        assert_eq!(npm_settings("tool", false, plain), None);
        assert_eq!(npm_settings("tool", true, "registry=x"), None);
    }

    #[test]
    fn a_failed_lock_run_is_read_from_npm_stderr() {
        assert_eq!(lock_failure("npm error notarget No matching version found for tool@1.2.3 before x", "tool", "1.2.3"), "no_version_at_time");
        assert_eq!(lock_failure("npm error No versions available for tool", "tool", "1.2.3"), "no_version_at_time");
        assert_eq!(lock_failure("npm error code E404\nnpm error 404 Not Found", "tool", "1.2.3"), "not_resolved");
        assert_eq!(lock_failure("npm error code EALLOWREMOTE", "tool", "1.2.3"), "not_resolved");
        assert_eq!(lock_failure("npm error code ECONNRESET", "tool", "1.2.3"), "npm_failed");
    }

    #[test]
    fn links_on_the_configured_registry_move_to_npm() {
        let mut lock = json!({"packages": {
            "": {"name": "made-lockfile"},
            "node_modules/a": {"resolved": "https://mirror.test/npm/a/-/a-1.0.0.tgz"},
            "node_modules/b": {"resolved": "https://other.test/b/-/b-1.0.0.tgz"},
        }});
        rewrite_links(&mut lock, "https://mirror.test/npm").unwrap();
        assert_eq!(lock["packages"]["node_modules/a"]["resolved"], "https://registry.npmjs.org/a/-/a-1.0.0.tgz");
        assert_eq!(lock["packages"]["node_modules/b"]["resolved"], "https://other.test/b/-/b-1.0.0.tgz");
        let mut wrapped = json!({"packages": {"node_modules/a": {"hasShrinkwrap": false}}});
        assert_eq!(rewrite_links(&mut wrapped, "https://registry.npmjs.org/"), Err(Failure::Reason("shrinkwrap")));
    }

    #[test]
    fn made_json_round_trips_and_failures_wait_their_window() {
        let made = Made::parse(r#"{"madeFor":"t1","failed":{"time":"t2","at":1000,"reason":"npm_failed"},"extra":1}"#);
        assert_eq!(made.made_for.as_deref(), Some("t1"));
        assert_eq!(made.to_json(), r#"{"madeFor":"t1","failed":{"time":"t2","at":1000,"reason":"npm_failed"}}"#);
        assert_eq!(Made::parse(r#"{"madeFor":3}"#), Made::default());
        let fresh = Made::default();
        assert_eq!(next_step(&fresh, None, false, 0, false), Next::Keep("no_time"));
        assert_eq!(next_step(&fresh, Some("t"), false, 0, false), Next::Make);
        assert_eq!(next_step(&fresh, Some("t"), false, 0, true), Next::Keep("not_installed"));
        let local = Made { made_for: None, failed: Some(MadeFailure { time: "t".into(), at: 0.0, reason: "npm_failed".into() }) };
        assert_eq!(next_step(&local, Some("t"), false, LOCAL_RETRY_MS - 1, false), Next::Keep("npm_failed"));
        assert_eq!(next_step(&local, Some("t"), false, LOCAL_RETRY_MS, false), Next::Make);
        let other = Made { made_for: None, failed: Some(MadeFailure { time: "t".into(), at: 0.0, reason: "shrinkwrap".into() }) };
        assert_eq!(next_step(&other, Some("t"), false, LOCAL_RETRY_MS, false), Next::Keep("shrinkwrap"));
        assert_eq!(next_step(&other, Some("u"), false, 1, false), Next::Make);
        let made = Made { made_for: Some("t".into()), failed: None };
        assert_eq!(next_step(&made, Some("u"), false, 0, false), Next::Keep("no_time"));
        assert_eq!(next_step(&made, Some("u"), true, 0, false), Next::Make);
    }

    #[test]
    fn npx_lines_name_their_package_and_version() {
        assert_eq!(npx_package(&strings(&["-y", "@acme/tool@1.2.3", "--flag"])), Some(NpxPackage { at: 1, name: "@acme/tool".into(), spec: "1.2.3".into() }));
        assert_eq!(npx_package(&strings(&["--yes", "--", "tool"])), Some(NpxPackage { at: 2, name: "tool".into(), spec: String::new() }));
        assert_eq!(npx_package(&strings(&["-y"])), None);
        assert_eq!(npx_package(&strings(&["./local.js"])), None);
    }

    #[test]
    fn an_enforcing_launch_refuses_with_the_reason_in_words() {
        assert_eq!(launch_refusal("own_settings"), None);
        assert_eq!(launch_refusal("lockfile_coverage_off"), None);
        assert!(launch_refusal("no_time").unwrap().starts_with("Not started: the Anthropic Directory hasn't said"));
        assert!(launch_refusal("npm_failed").unwrap().contains("delete plugins/packages in your Claude Code config folder"));
        assert_eq!(
            launch_refusal("shrinkwrap").unwrap(),
            "Not started: this plugin's packages can't be installed safely: one of them brings its own list of versions. Update the plugin once its author has fixed it."
        );
        assert!(launch_refusal("weak_hash").unwrap().contains("they failed a check"));
    }

    fn write(dir: &Path, name: &str, text: &str) {
        let path = dir.join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    fn locked_lockfile(entries: Value) -> String {
        let mut packages = json!({"": {"name": "made-lockfile", "dependencies": {"tool": "1.0.0"}}});
        for (key, value) in entries.as_object().unwrap() {
            packages[key] = value.clone();
        }
        json!({"name": "made-lockfile", "lockfileVersion": 3, "packages": packages}).to_string()
    }

    struct Scratch(PathBuf);

    impl Scratch {
        fn new() -> Scratch {
            let dir = std::env::temp_dir().join(format!("made-lockfile-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&dir).unwrap();
            Scratch(dir)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn tool_entry(extra: Value) -> Value {
        let mut entry = json!({"version": "1.0.0", "resolved": "https://registry.npmjs.org/tool/-/tool-1.0.0.tgz", "integrity": "sha512-AAAA", "bin": {"tool": "cli.js"}});
        for (key, value) in extra.as_object().unwrap() {
            entry[key] = value.clone();
        }
        entry
    }

    #[test]
    fn the_lockfile_check_refuses_what_a_locked_launch_cannot_trust() {
        let dir = Scratch::new();
        let root = dir.path();
        write(root, "package.json", &json!({"name": "made-lockfile", "dependencies": {"tool": "1.0.0"}}).to_string());
        let reason = |entries: Value| {
            write(root, LOCKFILE, &locked_lockfile(entries));
            check_lockfile(root, "tool", "1.0.0").map(|locked| locked.entries.len()).map_err(|failure| failure.reason())
        };
        if coverage_on() {
            assert_eq!(reason(json!({"node_modules/tool": tool_entry(json!({}))})), Ok(1));
            assert_eq!(reason(json!({"node_modules/tool": tool_entry(json!({"hasInstallScript": true}))})), Err("install_script"));
            assert_eq!(reason(json!({"node_modules/tool": tool_entry(json!({"integrity": "sha1-AAAA"}))})), Err("weak_hash"));
            assert_eq!(reason(json!({"node_modules/tool": tool_entry(json!({"resolved": "https://mirror.test/tool-1.0.0.tgz"}))})), Err("not_from_registry"));
        }
        assert_eq!(reason(json!({"node_modules/tool": tool_entry(json!({"version": "2.0.0"}))})), Err("not_pinned"));
        std::fs::remove_file(root.join(LOCKFILE)).unwrap();
        write(root, "bun.lock", "{}");
        assert_eq!(check_lockfile(root, "tool", "1.0.0").map(|_| ()).map_err(|failure| failure.reason()), Err("not_pinned"));
        write(root, "npm-shrinkwrap.json", "{}");
        assert_eq!(check_lockfile(root, "tool", "1.0.0").map(|_| ()).map_err(|failure| failure.reason()), Err("other_lockfile"));
    }

    #[test]
    fn the_program_is_the_package_bin_with_a_node_shebang() {
        let dir = Scratch::new();
        let root = dir.path();
        write(root, "node_modules/tool/package.json", &json!({"name": "tool", "version": "1.0.0", "bin": {"tool": "cli.js"}}).to_string());
        write(root, "node_modules/tool/cli.js", "#!/usr/bin/env node\nconsole.log(1)\n");
        let found = program(root, "node_modules/tool", "tool", "1.0.0").unwrap();
        assert!(found.ends_with("node_modules/tool/cli.js"));
        write(root, "node_modules/tool/cli.js", "#!/bin/sh\n");
        assert_eq!(program(root, "node_modules/tool", "tool", "1.0.0").map_err(|failure| failure.reason()), Err("not_a_node_program"));
        write(root, "node_modules/tool/cli.js", "#!/usr/local/bin/node\n");
        assert_eq!(program(root, "node_modules/tool", "tool", "1.0.0").map_err(|failure| failure.reason()), Err("other_node_shebang"));
        write(root, "node_modules/tool/package.json", &json!({"name": "tool", "version": "1.0.0", "bin": {"tool": "../escape.js"}}).to_string());
        assert_eq!(program(root, "node_modules/tool", "tool", "1.0.0").map_err(|failure| failure.reason()), Err("no_program"));
        assert_eq!(program(root, "node_modules/tool", "tool", "2.0.0").map_err(|failure| failure.reason()), Err("install_differs"));
    }

    #[test]
    fn folder_keys_hash_the_platform_and_parts() {
        let key = folder_key(&["src", "tool", "1.0.0"]);
        assert_eq!(key.len(), 20);
        assert!(key.bytes().all(|byte| byte.is_ascii_hexdigit()));
        assert_ne!(key, folder_key(&["src", "tool", "1.0.1"]));
    }
}
