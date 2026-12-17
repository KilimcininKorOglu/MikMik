use super::start::Log;
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashSet};
use std::io::{Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

pub(super) const MAX_BYTES: u64 = 67_108_864;
const PREFIX: &str = ".host-config-snapshot-";
const CLAIMS_MAX: u64 = 4_194_304;
const CHUNK: usize = 1_048_576;
const INSTALL_FILE_MAX: u64 = 8 * 1024 * 1024;

const RUNTIME: [&str; 75] = [
    ".claude.json",
    ".claude.json.backup",
    ".credentials.json",
    "projects",
    "sessions",
    "todos",
    "shell-snapshots",
    "statsig",
    "file-history",
    "history.jsonl",
    "ide",
    "logs",
    "backups",
    ".session_ingress_token",
    "policy-limits.json",
    "remote-settings.json",
    "policy-limits.json.signature.json",
    "policy-limits.json.signature-iat.json",
    "remote-settings.json.signature.json",
    "remote-settings.json.signature-iat.json",
    "policy-limits.json.stamp.json",
    "remote-settings.json.synced-at",
    "remote-settings-helper-consent",
    "remote-settings-consent.json",
    "hfi-auth.json",
    "config.json",
    "ccr-home-seed.json",
    "daemon",
    "jobs",
    "teams",
    "usage-data",
    "shares",
    "state",
    "uploads",
    "feedback",
    "feedback-bundles",
    "plans",
    "telemetry",
    "dump-prompts",
    "debug",
    "traces",
    "startup-perf",
    "cache",
    "mcp-discovery-cache",
    "mcp-needs-auth-cache.json",
    "gh-pr-status-cache.json",
    "tasks",
    "local",
    "antproto.json",
    "ccr",
    "session-env",
    "bridge-spawn",
    "child-logs",
    "active-time.json",
    "loop.md",
    "server-sessions.json",
    "image-cache",
    "paste-cache",
    "file-transfers",
    "mcp-skill-archives",
    "stats-cache.json",
    "computer-use.lock",
    "server.lock",
    "api-dumps",
    "chrome",
    "downloads",
    "local-settings",
    "project-settings",
    "remote",
    "remote-control",
    "scratch",
    "seed-admin",
    "storage-v2",
    "systemd",
    ".cc-writes",
];

const SYNCED: [&str; 7] = ["skills/synced", "skills/.trash", "skills/.staging", "skills/manifest.json", "plugins/synced", "plugins/packages", "plugins/.trash"];

const HEAP_FILES: [&str; 3] = ["settings.json", "settings.local.json", "claude.md"];

const MCP_TYPES: [&str; 7] = ["stdio", "sse", "http", "streamable-http", "ws", "sdk", "claudeai-proxy"];

const RUNNER_HOOKS: [&str; 2] = [".ccr-launcher", ".ccr-git"];

fn folded(name: &str) -> String {
    name.chars()
        .filter(|c| !matches!(*c, '\u{200c}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{206a}'..='\u{206f}' | '\u{feff}'))
        .map(|c| if c == '\u{1e9e}' { '\u{df}' } else { c })
        .collect::<String>()
        .to_uppercase()
        .to_lowercase()
}

fn skill_key(name: &str) -> String {
    let lower = folded(name).replace('\u{131}', "i").replace('\u{17f}', "s");
    let trimmed = lower.trim_end_matches(['.', ' ']);
    if trimmed.is_empty() { lower.clone() } else { trimmed.to_string() }
}

fn kept_top(name: &str) -> bool {
    static TMP: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(r"\.tmp\.(?:[0-9a-f]{8}|\d+\.[0-9a-f]{12})$").expect("pattern"));
    let name = folded(name);
    !RUNTIME.contains(&name.as_str()) && !name.starts_with('.') && !name.starts_with("daemon") && !name.starts_with("agent-memory") && !TMP.is_match(&name)
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Claims {
    All,
    Names(HashSet<String>),
}

fn read_claims(host: &Path) -> Claims {
    let path = host.join("skills").join("manifest.json");
    let text = match std::fs::metadata(&path) {
        Ok(meta) if meta.len() > CLAIMS_MAX => return Claims::All,
        Ok(_) => std::fs::read_to_string(&path),
        Err(error) => Err(error),
    };
    let text = match text {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound || error.raw_os_error() == Some(libc::ENOTDIR) => return Claims::Names(HashSet::new()),
        Err(_) => return Claims::All,
    };
    let Ok(Value::Object(manifest)) = serde_json::from_str::<Value>(&text) else { return Claims::All };
    let Some(skills) = manifest.get("skills").and_then(Value::as_array) else { return Claims::All };
    let list = |key: &str| match manifest.get(key) {
        None => Some(Vec::new()),
        Some(Value::Array(items)) => Some(items.iter().filter_map(Value::as_str).map(str::to_string).collect()),
        Some(_) => None,
    };
    let (Some(stale), Some(pending)) = (list("staleDirs"), list("pendingClaims")) else { return Claims::All };
    let mut names = HashSet::new();
    let pending = pending.into_iter().map(|claim| claim.split_once('/').map_or(claim.clone(), |(_, name)| name.to_string()));
    for name in skills.iter().filter_map(|s| s.get("name").and_then(Value::as_str).map(str::to_string)).chain(stale).chain(pending) {
        names.insert(skill_key(&name));
        if let Some(base) = Path::new(&name).file_name() {
            names.insert(skill_key(&base.to_string_lossy()));
        }
    }
    Claims::Names(names)
}

fn synced(rel: &str, parent: &str, name: &str, claims: &Claims) -> bool {
    SYNCED.contains(&folded(rel).as_str())
        || folded(parent) == "skills"
            && match claims {
                Claims::All => true,
                Claims::Names(names) => names.contains(&skill_key(name)),
            }
}

fn heap_file(rel: &str) -> bool {
    match rel.split_once('/') {
        None => HEAP_FILES.contains(&rel.to_lowercase().as_str()),
        Some((first, _)) => first.to_lowercase() == "hooks",
    }
}

#[derive(Debug, Clone)]
struct Entry {
    sha256: String,
    size: u64,
    mode: u32,
}

#[derive(Debug)]
enum Storage {
    Memory,
    Disk { dir: PathBuf, manifest: BTreeMap<String, Entry> },
}

#[derive(Debug)]
pub(super) struct Snapshot {
    source_dir: PathBuf,
    files: BTreeMap<String, (Vec<u8>, u32)>,
    mcp_servers: Option<Map<String, Value>>,
    storage: Storage,
    tampered: Mutex<Option<(String, String)>>,
}

#[derive(Debug, Clone)]
pub(super) struct NotApplied {
    source_dir: PathBuf,
    message: String,
}

#[derive(Debug)]
pub(super) enum Taken {
    Snapshot(Snapshot),
    NotApplied(NotApplied),
}

enum Failure {
    OverCap(u64, String),
    Io(std::io::Error),
    Changed(String),
}

impl Failure {
    fn message(&self) -> String {
        match self {
            Failure::OverCap(max, rel) => format!(
                "host config exceeds {max} bytes at {rel} \u{2014} reduce it or set SELF_HOSTED_RUNNER_HOST_CONFIG_DIR to a slimmer dir (the limit covers the whole directory with --host-config-snapshot memory, and only settings*.json, CLAUDE.md and hooks/ with --host-config-snapshot disk)"
            ),
            Failure::Io(error) => error.to_string(),
            Failure::Changed(message) => message.clone(),
        }
    }

    fn shown(&self) -> String {
        match self {
            Failure::OverCap(..) => format!("HostConfigOverCapError: {}", self.message()),
            _ => format!("Error: {}", self.message()),
        }
    }
}

impl From<std::io::Error> for Failure {
    fn from(error: std::io::Error) -> Failure {
        Failure::Io(error)
    }
}

fn missing(error: &std::io::Error) -> bool {
    error.kind() == std::io::ErrorKind::NotFound
}

fn join_rel(parent: &str, name: &str) -> String {
    if parent.is_empty() { name.to_string() } else { format!("{parent}/{name}") }
}

fn read_only_volume(host: &Path, mounts: &str) -> bool {
    let mut mounted = false;
    for line in mounts.lines() {
        let mut fields = line.split_ascii_whitespace().skip(4);
        let (Some(path), Some(options)) = (fields.next(), fields.next()) else { return false };
        let decoded = path.replace("\\040", " ").replace("\\011", "\t").replace("\\012", "\n").replace("\\134", "\\");
        let path = Path::new(&decoded);
        if path.starts_with(host) {
            if !options.split(',').any(|option| option == "ro") {
                return false;
            }
            mounted |= path == host;
        }
    }
    mounted
}

fn projected_root(host: &Path) -> Option<PathBuf> {
    if !cfg!(target_os = "linux") {
        return None;
    }
    let target = std::fs::read_link(host.join("..data")).ok()?;
    static DATE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(r"^\.\.[0-9]{4}_[0-9]{2}_[0-9]{2}_[0-9]{2}_[0-9]{2}_[0-9]{2}\.[0-9]+$").unwrap());
    if !DATE.is_match(target.to_str()?) {
        return None;
    }
    let root = std::fs::canonicalize(host).ok()?;
    if !read_only_volume(&root, &std::fs::read_to_string("/proc/self/mountinfo").ok()?) {
        return None;
    }
    let folder = root.join(target);
    std::fs::symlink_metadata(&folder).ok()?.is_dir().then_some(folder)
}

fn projection_item(host: &Path, volume: &Path, name: &str) -> bool {
    std::fs::read_link(host.join(name)).is_ok_and(|link| link.as_os_str() == Path::new("..data").join(name).as_os_str())
        && std::fs::symlink_metadata(volume.join(name)).is_ok_and(|meta| meta.is_file() || meta.is_dir())
}

fn capture_projection(host: &Path, volume: &Path, max: u64, secrets: &[&str], log: &Log) -> Result<BTreeMap<String, (Vec<u8>, u32)>, Failure> {
    let mut files = BTreeMap::new();
    let mut total = 0;
    let claims = read_claims(volume);
    for entry in std::fs::read_dir(volume)? {
        let entry = entry?;
        let Ok(name) = entry.file_name().into_string() else { continue };
        if !kept_top(&name) {
            continue;
        }
        if !projection_item(host, volume, &name) {
            log.line(&format!("[runner:warn] host config snapshot: left out {name}. An entry of a volume counts only where a link of its name leads to ..data/<name>, as Kubernetes lays it."));
            continue;
        }
        if entry.file_type()?.is_dir() {
            capture_memory(volume, &name, &mut files, &mut total, max, &claims)?;
        } else if heap_file(&name) {
            let mut file = open_plain(&entry.path())?;
            let meta = file.metadata()?;
            if meta.len() > max - total {
                return Err(Failure::OverCap(max, name));
            }
            let mut body = Vec::new();
            file.read_to_end(&mut body)?;
            total += body.len() as u64;
            files.insert(name, (body, meta.mode() & 0o777));
        } else {
            log.line(&format!("[runner:warn] host config snapshot: left out {name}. Where sessions need a file of another name, give it a path under hooks/ in the volume's items."));
        }
    }
    files.retain(|name, (body, _)| {
        let contains_secret = secrets.iter().any(|secret| !secret.is_empty() && body.windows(secret.len()).any(|part| part == secret.as_bytes()));
        if contains_secret {
            log.line(&format!("[runner:warn] host config snapshot: left out {name}: holds a runner's secret."));
        }
        !contains_secret
    });
    Ok(files)
}

fn capture_memory(host: &Path, rel: &str, files: &mut BTreeMap<String, (Vec<u8>, u32)>, bytes: &mut u64, max: u64, claims: &Claims) -> Result<(), Failure> {
    for entry in std::fs::read_dir(host.join(rel))? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if rel.is_empty() && !kept_top(&name) {
            continue;
        }
        let path = join_rel(rel, &name);
        if synced(&path, rel, &name, claims) {
            continue;
        }
        let kind = entry.file_type()?;
        if kind.is_dir() {
            capture_memory(host, &path, files, bytes, max, claims)?;
        } else if kind.is_file() {
            let full = host.join(&path);
            let meta = std::fs::metadata(&full)?;
            *bytes += meta.len();
            if *bytes > max {
                return Err(Failure::OverCap(max, path));
            }
            let buf = std::fs::read(&full)?;
            *bytes = *bytes + buf.len() as u64 - meta.len();
            if *bytes > max {
                return Err(Failure::OverCap(max, path));
            }
            files.insert(path, (buf, meta.mode() & 0o777));
        }
    }
    Ok(())
}

struct DirWrite(std::io::Error);

struct Disk<'a> {
    host: &'a Path,
    dir: &'a Path,
    files: &'a mut BTreeMap<String, (Vec<u8>, u32)>,
    bytes: &'a mut u64,
    heap: u64,
    max: u64,
    claims: &'a Claims,
    manifest: BTreeMap<String, Entry>,
    log: &'a Log,
}

enum DiskFailure {
    Capture(Failure),
    Write(DirWrite),
}

impl From<std::io::Error> for DiskFailure {
    fn from(error: std::io::Error) -> DiskFailure {
        DiskFailure::Capture(Failure::Io(error))
    }
}

fn disappeared(disk: &Disk<'_>, rel: &str) {
    disk.log.line(&format!("[runner:startup] host config snapshot: skipping {rel} (disappeared during capture)"));
}

fn capture_disk_dir(disk: &mut Disk<'_>, rel: &str) -> Result<(), DiskFailure> {
    for entry in std::fs::read_dir(disk.host.join(rel))? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if rel.is_empty() && !kept_top(&name) {
            continue;
        }
        let path = join_rel(rel, &name);
        if synced(&path, rel, &name, disk.claims) {
            continue;
        }
        let kind = entry.file_type()?;
        if kind.is_dir() {
            capture_disk_dir(disk, &path)?;
        } else if kind.is_file() {
            if heap_file(&path) {
                capture_heap_file(disk, &path)?;
            } else {
                copy_into_snapshot(disk, &path)?;
            }
        }
    }
    Ok(())
}

fn capture_heap_file(disk: &mut Disk<'_>, rel: &str) -> Result<(), DiskFailure> {
    let full = disk.host.join(rel);
    let meta = match std::fs::metadata(&full) {
        Ok(meta) => meta,
        Err(error) if missing(&error) => {
            disappeared(disk, rel);
            return Ok(());
        }
        Err(error) => return Err(error.into()),
    };
    disk.heap += meta.len();
    if disk.heap > disk.max {
        return Err(DiskFailure::Capture(Failure::OverCap(disk.max, rel.to_string())));
    }
    let buf = match std::fs::read(&full) {
        Ok(buf) => buf,
        Err(error) if missing(&error) => {
            disappeared(disk, rel);
            return Ok(());
        }
        Err(error) => return Err(error.into()),
    };
    disk.heap = disk.heap + buf.len() as u64 - meta.len();
    if disk.heap > disk.max {
        return Err(DiskFailure::Capture(Failure::OverCap(disk.max, rel.to_string())));
    }
    *disk.bytes += buf.len() as u64;
    disk.files.insert(rel.to_string(), (buf, meta.mode() & 0o777));
    Ok(())
}

fn open_plain(path: &Path) -> std::io::Result<std::fs::File> {
    std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(path)
}

fn copy_into_snapshot(disk: &mut Disk<'_>, rel: &str) -> Result<(), DiskFailure> {
    let mut source = match open_plain(&disk.host.join(rel)) {
        Ok(file) => file,
        Err(error) if missing(&error) => {
            disappeared(disk, rel);
            return Ok(());
        }
        Err(error) => return Err(error.into()),
    };
    let meta = source.metadata()?;
    if !meta.is_file() {
        return Ok(());
    }
    let target = disk.dir.join(rel);
    let mut out = target
        .parent()
        .map_or(Ok(()), std::fs::create_dir_all)
        .and_then(|()| std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&target))
        .map_err(|error| DiskFailure::Write(DirWrite(error)))?;
    let mut hash = Sha256::new();
    let mut size = 0u64;
    let mut chunk = vec![0u8; CHUNK];
    loop {
        let n = source.read(&mut chunk)?;
        if n == 0 {
            break;
        }
        hash.update(&chunk[..n]);
        out.write_all(&chunk[..n]).map_err(|error| DiskFailure::Write(DirWrite(error)))?;
        size += n as u64;
    }
    disk.manifest.insert(rel.to_string(), Entry { sha256: hex_digest(hash), size, mode: meta.mode() & 0o777 });
    *disk.bytes += size;
    Ok(())
}

fn hex_digest(hash: Sha256) -> String {
    hash.finalize().iter().map(|byte| format!("{byte:02x}")).collect()
}

fn host_label() -> String {
    let name: String = crate::platform::hostname().unwrap_or_default().chars().map(|c| if c.is_ascii_alphanumeric() || c == '_' || c == '.' { c } else { '_' }).take(64).collect();
    if name.is_empty() { "host".into() } else { name }
}

fn alive(pid: i32) -> bool {
    // SAFETY: signal 0 only checks that the process exists.
    unsafe { libc::kill(pid, 0) == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM) }
}

fn remove_stale(base: &Path, own: &[PathBuf], log: &Log) -> std::io::Result<()> {
    static NAME: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(r"^\.host-config-snapshot-([A-Za-z0-9_.]{1,64})-(\d+)-[A-Za-z0-9]{6}$").expect("pattern"));
    let label = host_label();
    let mut others = 0;
    for entry in std::fs::read_dir(base)? {
        let name = entry?.file_name().to_string_lossy().into_owned();
        let Some(found) = NAME.captures(&name) else { continue };
        if found[1] != label {
            others += 1;
            continue;
        }
        let path = base.join(&name);
        let pid: i64 = found[2].parse().unwrap_or(-1);
        if own.contains(&path) || (pid != i64::from(std::process::id()) && i32::try_from(pid).is_ok_and(alive)) {
            continue;
        }
        match std::fs::remove_dir_all(&path) {
            Ok(()) => log.line(&format!("[runner:startup] removed stale host config snapshot {}", path.display())),
            Err(error) => log.line(&format!("[runner:warn] could not remove stale host config snapshot {}: {error}", path.display())),
        }
    }
    if others > 0 {
        log.line(&format!("[runner:warn] kept {others} host config snapshot dir(s) from other hosts under {} \u{2014} concurrently running runners should not share a --base-dir filesystem", base.display()));
    }
    Ok(())
}

fn make_temp_dir(prefix: &Path) -> std::io::Result<PathBuf> {
    use std::os::unix::fs::DirBuilderExt;
    const LETTERS: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";
    loop {
        let tail: String = (0..6).map(|_| LETTERS[(super::start::rand_unit() * LETTERS.len() as f64) as usize % LETTERS.len()] as char).collect();
        let path = PathBuf::from(format!("{}{tail}", prefix.display()));
        match std::fs::DirBuilder::new().mode(0o700).create(&path) {
            Ok(()) => return Ok(path),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    }
}

enum DiskOutcome {
    Absent,
    Unavailable(String),
    Captured { dir: PathBuf, manifest: BTreeMap<String, Entry>, claims: Claims },
}

fn capture_disk(host: &Path, base: &Path, files: &mut BTreeMap<String, (Vec<u8>, u32)>, bytes: &mut u64, max: u64, log: &Log) -> Result<DiskOutcome, Failure> {
    if let Err(error) = remove_stale(base, &[], log) {
        return Ok(DiskOutcome::Unavailable(error.to_string()));
    }
    match std::fs::read_dir(host) {
        Err(error) if missing(&error) => return Ok(DiskOutcome::Absent),
        Err(error) => return Err(error.into()),
        Ok(_) => {}
    }
    let claims = read_claims(host);
    let dir = match make_temp_dir(&base.join(format!("{PREFIX}{}-{}-", host_label(), std::process::id()))) {
        Ok(dir) => dir,
        Err(error) => return Ok(DiskOutcome::Unavailable(error.to_string())),
    };
    let mut disk = Disk { host, dir: &dir, files, bytes, heap: 0, max, claims: &claims, manifest: BTreeMap::new(), log };
    match capture_disk_dir(&mut disk, "") {
        Ok(()) => {
            let manifest = std::mem::take(&mut disk.manifest);
            Ok(DiskOutcome::Captured { dir, manifest, claims })
        }
        Err(failure) => {
            let _ = std::fs::remove_dir_all(&dir);
            match failure {
                DiskFailure::Write(DirWrite(error)) => Ok(DiskOutcome::Unavailable(error.to_string())),
                DiskFailure::Capture(Failure::Io(error)) if missing(&error) => Err(Failure::Changed(format!("host config dir changed while it was being captured ({error})"))),
                DiskFailure::Capture(failure) => Err(failure),
            }
        }
    }
}

fn bad_server(value: &Value) -> Option<String> {
    let kind = |value: &Value| match value {
        Value::Null => "null",
        Value::Array(_) => "array",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Object(_) => "object",
    };
    let Value::Object(server) = value else { return Some(format!("a non-object value ({})", kind(value))) };
    match server.get("type") {
        None => (server.contains_key("url") && !server.contains_key("command")).then(|| "a \"url\" but no \"type\" (add \"type\": \"http\", \"sse\", or \"ws\")".to_string()),
        Some(Value::String(t)) if MCP_TYPES.contains(&t.as_str()) => None,
        Some(Value::String(t)) => Some(format!("unsupported type \"{t}\"")),
        Some(other) => Some(format!("a non-string type ({})", if matches!(other, Value::Null | Value::Array(_)) { "object" } else { kind(other) })),
    }
}

fn oauth_suffix() -> &'static str {
    if crate::runtime_env::var("CLAUDE_CODE_CUSTOM_OAUTH_URL").is_ok_and(|v| !v.is_empty()) { "-custom-oauth" } else { "" }
}

fn host_mcp_servers(host: &Path, host_dir_set: bool) -> Option<Map<String, Value>> {
    let text = if host_dir_set {
        let suffix = oauth_suffix();
        let names = [".config.json".to_string(), format!(".claude{suffix}.json"), ".claude.json".into(), ".claude-staging-oauth.json".into(), ".claude-local-oauth.json".into(), ".claude-custom-oauth.json".into()];
        let mut found = None;
        for name in names {
            match std::fs::read_to_string(host.join(&name)) {
                Ok(text) if !text.is_empty() => {
                    found = Some(text);
                    break;
                }
                Ok(_) => {}
                Err(error) if missing(&error) || matches!(error.raw_os_error(), Some(libc::EISDIR | libc::ELOOP)) => {}
                Err(_) => return None,
            }
        }
        found?
    } else {
        std::fs::read_to_string(crate::config::global_config_path()).ok()?
    };
    match serde_json::from_str::<Value>(&text).ok()?.get("mcpServers") {
        Some(Value::Object(servers)) if !servers.is_empty() => Some(servers.clone()),
        _ => None,
    }
}

fn contains(host: &Path, base: &Path) -> bool {
    let resolve = |path: &Path| std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    resolve(base).starts_with(resolve(host))
}

pub(super) fn capture_for_runner(host: &Path, host_dir_set: bool, disk_base: Option<&Path>, log: &Log, secret: &str, proxy_file: Option<&str>) -> Option<Taken> {
    if std::fs::symlink_metadata(host.join("..data")).is_ok_and(|m| m.is_symlink()) {
        if let Some(volume) = projected_root(host) {
            let proxy = proxy_file.map(std::fs::read_to_string).transpose();
            let client_key = crate::runtime_env::var_os("CLAUDE_CODE_CLIENT_KEY").map(std::fs::read_to_string).transpose();
            let captured = match (proxy, client_key) {
                (Ok(proxy), Ok(key)) => capture_projection(host, &volume, MAX_BYTES, &[secret, proxy.as_deref().unwrap_or("").trim(), key.as_deref().unwrap_or("").trim()], log),
                _ => Err(Failure::Changed("the runner's proxy authorization or client key could not be read".into())),
            };
            match captured {
                Ok(files) if projected_root(host).as_deref() == Some(&volume) => {
                    log.line(&format!("[runner:warn] host config read from mounted volumes; the permission rules, hooks and other settings that are copied from them apply to sessions: {}", host.display()));
                    return Some(Taken::Snapshot(Snapshot { source_dir: host.to_owned(), files, mcp_servers: None, storage: Storage::Memory, tampered: Mutex::new(None) }));
                }
                result => {
                    let message = result.err().map_or_else(|| "host config dir changed during capture".into(), |error| error.message());
                    log.line(&format!("[runner:warn] host config can't be copied: {message}"));
                    return Some(Taken::NotApplied(NotApplied { source_dir: host.to_owned(), message }));
                }
            }
        }
        log.line(&format!("[runner:warn] host config snapshot: left out links in {}. A folder with a ..data link counts as a Kubernetes volume only on Linux, and only where it is a read-only mount.", host.display()));
    }
    if host_dir_set && !host.is_dir() {
        log.line(&format!("[runner:warn] host config can't be copied from {}. Correct the path, or create the folder empty (owned by root or read-only) if sessions need none, then restart the runner.", host.display()));
    }
    capture(host, host_dir_set, disk_base, log)
}

pub(super) fn settings(taken: Option<&Taken>) -> Map<String, Value> {
    let Some(Taken::Snapshot(snapshot)) = taken else { return Map::new() };
    snapshot.files.get("settings.json").and_then(|(body, _)| serde_json::from_slice(body).ok()).unwrap_or_default()
}

pub(super) fn capture(host: &Path, host_dir_set: bool, disk_base: Option<&Path>, log: &Log) -> Option<Taken> {
    capture_capped(host, host_dir_set, disk_base, MAX_BYTES, log)
}

fn capture_capped(host: &Path, host_dir_set: bool, disk_base: Option<&Path>, max: u64, log: &Log) -> Option<Taken> {
    let mut files = BTreeMap::new();
    let mut bytes = 0u64;
    let mut storage = Storage::Memory;
    let mut claims = Claims::Names(HashSet::new());
    let shown = host.display();
    let captured = (|| -> Result<(), Failure> {
        let mut memory = disk_base.is_none();
        if let Some(base) = disk_base {
            if contains(host, base) {
                log.line(&format!("[runner:startup] host config dir {shown} contains --base-dir {}; using --host-config-snapshot memory for this run", base.display()));
                memory = true;
            } else {
                match capture_disk(host, base, &mut files, &mut bytes, max, log)? {
                    DiskOutcome::Absent => {}
                    DiskOutcome::Unavailable(error) => {
                        log.line(&format!("[runner:startup] host config disk snapshot under {} failed ({error}); falling back to memory mode", base.display()));
                        files.clear();
                        bytes = 0;
                        memory = true;
                    }
                    DiskOutcome::Captured { dir, manifest, claims: found } => {
                        storage = Storage::Disk { dir, manifest };
                        claims = found;
                    }
                }
            }
        }
        if memory {
            claims = read_claims(host);
            capture_memory(host, "", &mut files, &mut bytes, max, &claims)?;
        }
        if claims == Claims::All {
            log.line(&format!(
                "[runner:startup] {} exists but is unreadable or malformed \u{2014} cannot tell org-synced skills from your own, so NO skills were seeded into sessions; delete that file (bookkeeping from an older skills-sync layout) to seed {} again",
                host.join("skills").join("manifest.json").display(),
                host.join("skills").display()
            ));
        }
        Ok(())
    })();
    match captured {
        Ok(()) => {}
        Err(Failure::Io(error)) if missing(&error) => {}
        Err(failure) => {
            log.line(&format!("[runner:startup] host config snapshot from {shown} failed (sessions will start with empty config): {}", failure.shown()));
            if let Storage::Disk { dir, .. } = &storage {
                let _ = std::fs::remove_dir_all(dir);
            }
            return Some(Taken::NotApplied(NotApplied { source_dir: host.to_path_buf(), message: failure.message() }));
        }
    }
    let mut servers = host_mcp_servers(host, host_dir_set);
    if let Some(found) = &mut servers {
        let names: Vec<String> = found.keys().cloned().collect();
        for name in names {
            if let Some(why) = bad_server(&found[&name]) {
                log.line(&format!("[runner:warn] host mcpServers entry \"{name}\" has {why} \u{2014} ignoring (the Claude child would drop it silently)"));
                found.remove(&name);
            }
        }
    }
    let servers = servers.filter(|s| !s.is_empty());
    let count = files.len() + if let Storage::Disk { manifest, .. } = &storage { manifest.len() } else { 0 };
    if count == 0 && servers.is_none() {
        if let Storage::Disk { dir, .. } = &storage {
            let _ = std::fs::remove_dir_all(dir);
        }
        return None;
    }
    let with_servers = servers.as_ref().map(|s| format!(", {} mcpServer(s)", s.len())).unwrap_or_default();
    let kib = format!("{:.1}", bytes as f64 / 1024.0);
    log.line(&match &storage {
        Storage::Disk { dir, .. } => format!("[runner:startup] host config snapshot (disk): {count} file(s), {kib} KiB from {shown} \u{2192} {}{with_servers}", dir.display()),
        Storage::Memory => format!("[runner:startup] host config snapshot: {count} file(s), {kib} KiB from {shown}{with_servers}"),
    });
    Some(Taken::Snapshot(Snapshot { source_dir: host.to_path_buf(), files, mcp_servers: servers, storage, tampered: Mutex::new(None) }))
}

pub(super) fn remove(taken: &Taken) {
    if let Taken::Snapshot(Snapshot { storage: Storage::Disk { dir, .. }, .. }) = taken {
        let _ = std::fs::remove_dir_all(dir);
    }
}

pub(super) fn disk_dir(taken: &Taken) -> Option<&Path> {
    match taken {
        Taken::Snapshot(Snapshot { storage: Storage::Disk { dir, .. }, .. }) => Some(dir),
        _ => None,
    }
}

pub(super) fn not_applied_notice(not: &NotApplied) -> String {
    format!(
        "Host config from {} was not applied: {}. This session has none of the runner operator's user-level settings, skills, plugins or MCP servers. Operators: see --host-config-snapshot in the self-hosted runner guide; large plugin sets can also be pre-populated with CLAUDE_CODE_PLUGIN_SEED_DIR.",
        not.source_dir.display(),
        not.message
    )
}

pub(super) fn partial_notice(snapshot: &Snapshot, error: &str) -> String {
    format!(
        "Host config from {} was only partially applied: {error}. Some of the runner operator's user-level settings, skills, plugins or MCP servers may be missing from this session. Operators: check free space and health of the runner's --base-dir.",
        snapshot.source_dir.display()
    )
}

enum SeedError {
    Tampered(String, String),
    Target(PathBuf, &'static str),
    Read(String, String),
    Other(std::io::Error),
}

impl SeedError {
    fn message(&self) -> String {
        match self {
            SeedError::Tampered(rel, what) => format!("Host config snapshot was modified after runner startup ({rel}: {what}) \u{2014} restart the runner; it will not start sessions until then"),
            SeedError::Target(path, kind) => format!(
                "Session path {} exists and is not a plain {kind} \u{2014} refusing to use it; this session was not started. Remove that entry: an earlier pickup of the session may have left it there, and if you made it yourself, use a plain {kind} instead. The runner keeps serving other sessions and does not need a restart",
                path.display()
            ),
            SeedError::Read(rel, code) => format!("Host config snapshot entry {rel} could not be read ({code}) \u{2014} session not started; it will be retried on the next session"),
            SeedError::Other(error) => error.to_string(),
        }
    }
}

impl From<std::io::Error> for SeedError {
    fn from(error: std::io::Error) -> SeedError {
        SeedError::Other(error)
    }
}

fn code(error: &std::io::Error) -> String {
    match error.raw_os_error() {
        Some(libc::ENOENT) => "ENOENT".into(),
        Some(libc::ELOOP) => "ELOOP".into(),
        Some(libc::ENOTDIR) => "ENOTDIR".into(),
        Some(libc::EISDIR) => "EISDIR".into(),
        Some(libc::EACCES) => "EACCES".into(),
        Some(libc::EPERM) => "EPERM".into(),
        Some(libc::EIO) => "EIO".into(),
        _ => super::start::errno_name(error),
    }
}

fn gone_because(code: &str) -> String {
    match code {
        "ENOENT" => "missing".into(),
        "ELOOP" => "replaced by a symlink".into(),
        "ENOTDIR" => "a parent directory was replaced".into(),
        "EISDIR" => "replaced by a directory".into(),
        _ => format!("no longer readable by the runner ({code})"),
    }
}

struct Seeding {
    files: usize,
    bytes: u64,
    names: Vec<String>,
    published: Vec<PathBuf>,
}

fn plain_dir(path: &Path) -> Result<(), SeedError> {
    use std::os::unix::fs::DirBuilderExt;
    let meta = match std::fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(error) if missing(&error) => match std::fs::DirBuilder::new().mode(0o700).create(path) {
            Ok(()) => return Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => std::fs::symlink_metadata(path)?,
            Err(error) => return Err(error.into()),
        },
        Err(error) => return Err(error.into()),
    };
    if meta.is_dir() { Ok(()) } else { Err(SeedError::Target(path.to_path_buf(), "directory")) }
}

fn parents(dir: &Path, rel: &str, made: &mut HashSet<String>) -> Result<(), SeedError> {
    let parts: Vec<&str> = rel.split('/').collect();
    let mut at = String::new();
    for part in &parts[..parts.len().saturating_sub(1)] {
        at = join_rel(&at, part);
        if made.contains(&at) {
            continue;
        }
        let path = dir.join(&at);
        let meta = match std::fs::symlink_metadata(&path) {
            Ok(meta) => Some(meta),
            Err(error) if missing(&error) => match std::fs::create_dir(&path) {
                Ok(()) => None,
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => Some(std::fs::symlink_metadata(&path)?),
                Err(error) => return Err(error.into()),
            },
            Err(error) => return Err(error.into()),
        };
        if meta.is_some_and(|meta| !meta.is_dir()) {
            return Err(SeedError::Target(path, "directory"));
        }
        made.insert(at.clone());
    }
    Ok(())
}

fn publish(dir: &Path, rel: &str, mode: u32, seeding: &mut Seeding, write: impl FnOnce(&mut std::fs::File) -> Result<(), SeedError>) -> Result<(), SeedError> {
    let target = dir.join(rel);
    match std::fs::symlink_metadata(&target) {
        Ok(meta) if !meta.is_file() && !meta.file_type().is_symlink() => return Err(SeedError::Target(target, "file")),
        Ok(_) => {}
        Err(error) if missing(&error) => {}
        Err(error) => return Err(error.into()),
    }
    let name = target.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let temp = target.with_file_name(format!(".{name}.seed-{}", &uuid::Uuid::new_v4().simple().to_string()[..8]));
    let mut file = std::fs::OpenOptions::new().write(true).create_new(true).mode(mode).open(&temp)?;
    let written = write(&mut file).and_then(|()| {
        drop(file);
        std::fs::rename(&temp, &target).map_err(SeedError::from)
    });
    if let Err(error) = written {
        let _ = std::fs::remove_file(&temp);
        return Err(error);
    }
    seeding.published.push(target);
    Ok(())
}

fn copy_checked(snapshot_dir: &Path, dir: &Path, rel: &str, entry: &Entry, seeding: &mut Seeding) -> Result<(), SeedError> {
    let path = snapshot_dir.join(rel);
    let mut source = match open_plain(&path) {
        Ok(file) => file,
        Err(error) => {
            let code = code(&error);
            if ["ENOENT", "ELOOP", "ENOTDIR", "EISDIR", "EACCES", "EPERM"].contains(&code.as_str()) {
                return Err(SeedError::Tampered(rel.into(), gone_because(&code)));
            }
            if let Ok(meta) = std::fs::symlink_metadata(&path) {
                use std::os::unix::fs::FileTypeExt;
                let kind = meta.file_type();
                if !kind.is_file() {
                    let what = if kind.is_socket() {
                        "replaced by a socket"
                    } else if kind.is_char_device() || kind.is_block_device() {
                        "replaced by a device node"
                    } else {
                        "no longer a regular file"
                    };
                    return Err(SeedError::Tampered(rel.into(), what.into()));
                }
            }
            return Err(SeedError::Read(rel.into(), code));
        }
    };
    let meta = source.metadata().map_err(|error| SeedError::Read(rel.into(), code(&error)))?;
    if !meta.is_file() {
        return Err(SeedError::Tampered(rel.into(), "no longer a regular file".into()));
    }
    if meta.len() != entry.size {
        return Err(SeedError::Tampered(rel.into(), format!("size is {} bytes, was {}", meta.len(), entry.size)));
    }
    publish(dir, rel, entry.mode, seeding, |out| {
        let mut hash = Sha256::new();
        let mut left = entry.size;
        let mut chunk = vec![0u8; CHUNK];
        while left > 0 {
            let want = chunk.len().min(usize::try_from(left).unwrap_or(usize::MAX));
            let n = source.read(&mut chunk[..want]).map_err(|error| SeedError::Read(rel.into(), code(&error)))?;
            if n == 0 {
                return Err(SeedError::Tampered(rel.into(), "shrank while being copied".into()));
            }
            hash.update(&chunk[..n]);
            out.write_all(&chunk[..n])?;
            left -= n as u64;
        }
        if hex_digest(hash) != entry.sha256 {
            return Err(SeedError::Tampered(rel.into(), "content changed".into()));
        }
        Ok(())
    })
}

fn write_seed(dir: &Path, snapshot: &Snapshot, suffix: &str, user_id: Option<&str>, seeding: &mut Seeding, log: &Log) -> Result<(), SeedError> {
    let mut made = HashSet::new();
    plain_dir(dir)?;
    let hooks = dir.join("hooks");
    if std::fs::symlink_metadata(&hooks).is_ok_and(|meta| !meta.is_dir()) {
        log.line(&format!("[runner:session] {} exists and is not a plain directory \u{2014} not following", hooks.display()));
        return Err(SeedError::Target(hooks, "directory"));
    }
    let disk = matches!(snapshot.storage, Storage::Disk { .. });
    for (rel, (buf, mode)) in &snapshot.files {
        let lower = rel.to_lowercase();
        if RUNNER_HOOKS.iter().any(|hook| lower.starts_with(&format!("hooks/{hook}/")) || lower == format!("hooks/{hook}")) {
            continue;
        }
        parents(dir, rel, &mut made)?;
        publish(dir, rel, *mode, seeding, |out| out.write_all(buf).map_err(SeedError::from))?;
        if !disk {
            seeding.names.push(rel.clone());
        }
        seeding.files += 1;
        seeding.bytes += buf.len() as u64;
    }
    if let Storage::Disk { dir: snapshot_dir, manifest } = &snapshot.storage {
        if !manifest.is_empty() {
            let base = snapshot_dir.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            match std::fs::symlink_metadata(snapshot_dir) {
                Ok(meta) if meta.is_dir() => {}
                Ok(_) => return Err(replaced(&base, snapshot_dir)),
                Err(error) if missing(&error) => return Err(replaced(&base, snapshot_dir)),
                Err(error) => return Err(SeedError::Read(base, code(&error))),
            }
        }
        for (rel, entry) in manifest {
            parents(dir, rel, &mut made)?;
            copy_checked(snapshot_dir, dir, rel, entry, seeding)?;
            seeding.files += 1;
            seeding.bytes += entry.size;
        }
    }
    if let Some(servers) = &snapshot.mcp_servers {
        let mut config = Map::new();
        config.insert("mcpServers".into(), Value::Object(servers.clone()));
        if let Some(id) = user_id {
            config.insert("userID".into(), Value::String(id.to_string()));
        }
        let text = Value::Object(config).to_string();
        publish(dir, &format!(".claude{suffix}.json"), 0o600, seeding, |out| out.write_all(text.as_bytes()).map_err(SeedError::from))?;
    }
    Ok(())
}

fn replaced(base: &str, dir: &Path) -> SeedError {
    SeedError::Tampered(base.to_string(), format!("the snapshot directory {} was removed or replaced after runner startup (another runner or a cleanup job sharing --base-dir?)", dir.display()))
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Seeded {
    Seeded,
    Partial(String),
}

pub(super) fn seed(dir: &Path, snapshot: &Snapshot, suffix: &str, user_id: Option<&str>, log: &Log) -> Result<Seeded, String> {
    if let Some((rel, what)) = snapshot.tampered.lock().unwrap().clone() {
        let refused = SeedError::Tampered(rel, format!("{what}; found by an earlier session on this runner")).message();
        log.line(&format!("[runner:error] {refused}"));
        return Err(refused);
    }
    let mut seeding = Seeding { files: 0, bytes: 0, names: Vec::new(), published: Vec::new() };
    match write_seed(dir, snapshot, suffix, user_id, &mut seeding, log) {
        Ok(()) => {
            if seeding.files > 0 || snapshot.mcp_servers.is_some() {
                let servers = snapshot.mcp_servers.as_ref().map(|s| format!(".claude.json[mcpServers\u{d7}{}]", s.len()));
                let what = if matches!(snapshot.storage, Storage::Disk { .. }) {
                    std::iter::once(format!("{} file(s), {:.1} KiB", seeding.files, seeding.bytes as f64 / 1024.0)).chain(servers).collect::<Vec<_>>().join(", ")
                } else {
                    seeding.names.iter().cloned().chain(servers).collect::<Vec<_>>().join(", ")
                };
                log.debug(&format!("[runner:session] Seeded {what} from host config snapshot ({})", snapshot.source_dir.display()));
            }
            Ok(Seeded::Seeded)
        }
        Err(SeedError::Other(error)) => {
            log.line(&format!("[runner:session] Seed write to {} failed (best-effort): Error: {error}", dir.display()));
            Ok(Seeded::Partial(error.to_string()))
        }
        Err(error) => {
            let message = error.message();
            if let SeedError::Tampered(rel, what) = &error {
                let mut memo = snapshot.tampered.lock().unwrap();
                let first = memo.is_none();
                if first {
                    *memo = Some((rel.clone(), what.clone()));
                }
                log.line(&format!("[runner:error] {message}"));
                if first {
                    log.line("[runner:error] this runner now refuses to start sessions until it is restarted \u{2014} replace it");
                }
            } else {
                log.line(&format!("[runner:error] {message}"));
            }
            for path in seeding.published.iter().rev() {
                if let Err(error) = std::fs::remove_file(path) {
                    if !missing(&error) {
                        log.line(&format!("[runner:error] could not remove the files seeded into {}: {error}", dir.display()));
                        break;
                    }
                }
            }
            Err(message)
        }
    }
}

pub(super) fn install_id(path: &Path, log: &Log) -> Option<String> {
    static ID: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(r"^[0-9a-f]{64}$").expect("pattern"));
    let meta = match std::fs::symlink_metadata(path) {
        Err(error) if missing(&error) => return None,
        other => other,
    };
    let parsed = meta
        .ok()
        .filter(|meta| meta.is_file() && meta.nlink() == 1 && meta.len() <= INSTALL_FILE_MAX)
        .and_then(|_| open_plain(path).ok())
        .and_then(|mut file| {
            let mut text = String::new();
            file.read_to_string(&mut text).ok().map(|_| text)
        })
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .filter(Value::is_object);
    let Some(config) = parsed else {
        log.line(&format!(
            "[runner:warn] could not read the install ID in {} (a link, over 8 MiB, not JSON, or a disk that did not answer); if the session starts under a new ID, mods from a managed marketplace may not load as managed",
            path.display()
        ));
        return None;
    };
    config.get("userID").and_then(Value::as_str).filter(|id| ID.is_match(id)).map(str::to_string)
}

#[cfg(test)]
mod tests;
