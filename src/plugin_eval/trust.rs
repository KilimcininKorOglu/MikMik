use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::path::{Path, PathBuf};

use super::{errno_code, is_within, quote_name, resolve_lexically, strictly_inside, vet_repo_path};

pub(crate) const NOT_OWNED: &str =
    "is not owned by you, is writable by other users, is a symlink, or could not be fully examined (see --debug)";

const TREE_MAX_DEPTH: usize = 12;
const GIT_DEPTH: usize = 100;
const GIT_MAX_DEPTH: usize = GIT_DEPTH + 8;
const OBJECT_STORE_MAX_ENTRIES: usize = 200_000;
const OBJECT_STORE_MAX_DEPTH: usize = 8;
pub(crate) const TREE_MAX_ENTRIES: usize = 20_000;
const MODE_PROBE_PREFIX: &str = ".claude-eval-modes-";
const MODE_PROBE_STALE_MS: u128 = 600_000;

const USERDB_DIRS: [&str; 5] = ["/etc/userdb", "/run/userdb", "/run/host/userdb", "/usr/local/lib/userdb", "/usr/lib/userdb"];
const USERDB_SOCKETS: &str = "/run/systemd/userdb";
const USERDB_DEFAULT_SERVICES: [&str; 4] =
    ["io.systemd.NameServiceSwitch", "io.systemd.Multiplexer", "io.systemd.DynamicUser", "io.systemd.DropIn"];

#[derive(Clone, Debug, Default)]
pub(crate) struct GroupEntry {
    pub(crate) name: String,
    pub(crate) members: Vec<String>,
    pub(crate) primary_members: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct SudoInvoker {
    uid: u32,
    gid: u32,
    user: String,
}

#[derive(Debug, Default)]
pub(crate) struct TrustCtx {
    pub(crate) consent_root: Option<PathBuf>,
    pub(crate) real_cwd: Option<PathBuf>,
    pub(crate) tree_max_entries: usize,
    pub(crate) skill_folder_probes: HashMap<PathBuf, bool>,
    pub(crate) groups: Option<HashMap<u32, GroupEntry>>,
    groups_loaded: bool,
    pub(crate) groups_unverifiable_why: Option<String>,
    modes_by_device: HashMap<u64, bool>,
    verdicts: HashMap<String, bool>,
    reasons: HashMap<PathBuf, String>,
    root_realpaths: HashMap<PathBuf, Result<PathBuf, Option<String>>>,
    sudo_verified: Option<bool>,
    sudo_primary_gid: Option<u32>,
    passwd_text: Option<Option<String>>,
    container_evidence: Option<bool>,
    local_uids: Option<HashSet<u32>>,
    local_gids: Option<HashSet<u32>>,
    username: Option<Option<String>>,
    tmpdir_device: Option<Option<u64>>,
    swept_probe_parents: HashSet<PathBuf>,
}

impl TrustCtx {
    pub(crate) fn new() -> Self {
        TrustCtx { tree_max_entries: TREE_MAX_ENTRIES, ..Default::default() }
    }

    #[cfg(test)]
    fn with_groups(groups: HashMap<u32, GroupEntry>) -> Self {
        TrustCtx { tree_max_entries: TREE_MAX_ENTRIES, groups: Some(groups), groups_loaded: true, ..Default::default() }
    }
}

pub(crate) fn display_path(text: &str) -> String {
    static ESCAPE_LIKE: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r"\\(u[0-9a-fA-F]{4})").expect("static regex"));
    super::ascii_escape(&ESCAPE_LIKE.replace_all(text, r"\u005c$1"))
}

pub(crate) fn display_quoted(text: &str) -> String {
    let shown = display_path(text);
    if matches!(crate::config::growthbook_feature("bot_protected_tengu_soft_hellman"), Some(serde_json::Value::Bool(false))) {
        return shown;
    }
    let kept = shown.trim_end();
    let mut out = kept.to_string();
    for ch in shown[kept.len()..].chars() {
        out.push_str(&format!("\\u{{{:X}}}", ch as u32));
    }
    out
}

fn path_text(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

fn warn(message: &str) {
    crate::skills::debug_log_at("WARN", message);
}

#[cfg(unix)]
fn current_uid() -> Option<u32> {
    // SAFETY: getuid has no preconditions.
    Some(unsafe { libc::getuid() })
}

#[cfg(not(unix))]
fn current_uid() -> Option<u32> {
    None
}

#[cfg(unix)]
fn current_gid() -> Option<u32> {
    // SAFETY: getgid has no preconditions.
    Some(unsafe { libc::getgid() })
}

#[cfg(not(unix))]
fn current_gid() -> Option<u32> {
    None
}

fn platform() -> &'static str {
    crate::terminal_io::platform()
}

fn env_id(name: &str) -> Option<u32> {
    crate::runtime_env::var(name).ok()?.trim().parse().ok()
}

fn in_container(ctx: &TrustCtx) -> bool {
    Path::new("/.dockerenv").exists() || ctx.container_evidence == Some(true)
}

fn sudo_invoker(ctx: &TrustCtx) -> Option<SudoInvoker> {
    if current_uid() != Some(0) {
        return None;
    }
    let uid = env_id("SUDO_UID")?;
    let gid = env_id("SUDO_GID")?;
    let user = crate::runtime_env::var("SUDO_USER").ok()?;
    (ctx.sudo_verified == Some(true)).then(|| SudoInvoker { uid, gid: ctx.sudo_primary_gid.unwrap_or(gid), user })
}

fn owner_is_user(uid: u32, ctx: &TrustCtx) -> bool {
    let Some(me) = current_uid() else { return true };
    if me != 0 {
        return uid == me;
    }
    if let Some(invoker) = sudo_invoker(ctx) {
        return uid == 0 || uid == invoker.uid;
    }
    uid == 0 || (in_container(ctx) && ctx.local_uids.as_ref().is_some_and(|uids| !uids.contains(&uid)))
}

fn primary_gid(ctx: &TrustCtx) -> Option<u32> {
    current_gid()?;
    sudo_invoker(ctx).map(|invoker| invoker.gid).or_else(current_gid)
}

fn group_is_user(gid: u32, ctx: &mut TrustCtx) -> bool {
    let Some(my_gid) = current_gid() else { return true };
    if platform() == "macos" {
        return false;
    }
    if current_uid() == Some(0) {
        return match sudo_invoker(ctx) {
            None => gid == 0 || (in_container(ctx) && ctx.local_gids.as_ref().is_some_and(|gids| !gids.contains(&gid))),
            Some(invoker) => gid == invoker.gid && private_group(ctx, invoker.gid, invoker.uid, Some(&invoker.user)),
        };
    }
    let user = username(ctx);
    gid == my_gid && private_group(ctx, gid, current_uid().unwrap_or(u32::MAX), user.as_deref())
}

fn private_group(ctx: &TrustCtx, gid: u32, uid: u32, user: Option<&str>) -> bool {
    let Some(user) = user.filter(|user| !user.is_empty()) else { return false };
    if gid != uid {
        return false;
    }
    ctx.groups.as_ref().and_then(|groups| groups.get(&gid)).is_some_and(|entry| {
        entry.name == user && entry.members.iter().all(|member| member == user) && entry.primary_members.iter().all(|member| member == user)
    })
}

fn username(ctx: &mut TrustCtx) -> Option<String> {
    if let Some(cached) = &ctx.username {
        return cached.clone();
    }
    let name = account_name();
    ctx.username = Some(name.clone());
    name
}

#[cfg(unix)]
fn account_name() -> Option<String> {
    // SAFETY: getpwuid returns a pointer into static storage or null; the
    // name is copied before any other call.
    unsafe {
        let entry = libc::getpwuid(libc::getuid());
        if entry.is_null() || (*entry).pw_name.is_null() {
            return None;
        }
        Some(std::ffi::CStr::from_ptr((*entry).pw_name).to_string_lossy().into_owned())
    }
}

#[cfg(not(unix))]
fn account_name() -> Option<String> {
    crate::runtime_env::var("USERNAME").ok()
}

fn userdb_extended() -> bool {
    match std::fs::read_dir(USERDB_SOCKETS) {
        Ok(entries) => {
            if entries.flatten().any(|entry| !USERDB_DEFAULT_SERVICES.contains(&entry.file_name().to_string_lossy().as_ref())) {
                return true;
            }
        }
        Err(error) => {
            if !matches!(errno_code(&error).as_deref(), Some("ENOENT" | "ENOTDIR")) {
                return true;
            }
        }
    }
    for dir in USERDB_DIRS {
        match std::fs::read_dir(dir) {
            Ok(entries) => {
                if entries.flatten().any(|entry| entry.file_name().to_string_lossy().ends_with(".membership")) {
                    return true;
                }
            }
            Err(error) => {
                if !matches!(errno_code(&error).as_deref(), Some("ENOENT" | "ENOTDIR")) {
                    return true;
                }
            }
        }
    }
    false
}

fn load_groups(ctx: &mut TrustCtx) {
    if ctx.groups_loaded {
        return;
    }
    ctx.groups_loaded = true;
    verify_sudo(ctx);
    read_group_facts(ctx);
}

fn passwd_text(ctx: &mut TrustCtx) -> Option<String> {
    if ctx.passwd_text.is_none() {
        ctx.passwd_text = Some(std::fs::read_to_string("/etc/passwd").ok());
    }
    ctx.passwd_text.clone().flatten()
}

fn js_number(text: &str) -> Option<f64> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Some(0.0);
    }
    trimmed.parse::<f64>().ok().filter(|value| value.is_finite() || trimmed.contains("Infinity"))
}

fn js_uint(text: &str) -> Option<u32> {
    js_number(text).filter(|value| value.fract() == 0.0 && *value >= 0.0 && *value <= u32::MAX as f64).map(|value| value as u32)
}

fn parse_int(text: &str) -> Option<i64> {
    let trimmed = text.trim_start();
    let (sign, rest) = match trimmed.strip_prefix('-') {
        Some(rest) => (-1, rest),
        None => (1, trimmed.strip_prefix('+').unwrap_or(trimmed)),
    };
    let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
    if digits.is_empty() {
        return None;
    }
    digits.parse::<i64>().ok().map(|value| value * sign)
}

fn run_id(args: &[&str]) -> (i32, String) {
    for program in ["/usr/bin/id", "/bin/id"] {
        let output = crate::platform::command(program)
            .args(args)
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("LC_ALL", "C")
            .env("USER_TYPE", "external")
            .env("NODE_ENV", "production")
            .current_dir("/")
            .output();
        let Ok(output) = output else { continue };
        let code = output.status.code().unwrap_or(1);
        let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
        if code == 0 || !output.stderr.is_empty() || !stdout.is_empty() {
            return (code, stdout);
        }
    }
    (1, String::new())
}

fn verify_sudo(ctx: &mut TrustCtx) {
    static ACCOUNT: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r"^[A-Za-z0-9._][A-Za-z0-9._-]*\$?$").expect("static regex"));
    if current_uid() != Some(0) {
        return;
    }
    let (Ok(user), Some(sudo_uid), Some(sudo_gid)) = (crate::runtime_env::var("SUDO_USER"), env_id("SUDO_UID"), env_id("SUDO_GID")) else {
        return;
    };
    if !ACCOUNT.is_match(&user) {
        ctx.sudo_verified = Some(false);
        return;
    }
    let row = passwd_text(ctx).and_then(|text| {
        text.split('\n').find(|line| line.starts_with(&format!("{user}:"))).map(|line| line.split(':').map(str::to_string).collect::<Vec<_>>())
    });
    let (uid_matches, primary) = match row {
        Some(fields) => (
            fields.get(2).and_then(|uid| js_uint(uid)) == Some(sudo_uid),
            fields.get(3).and_then(|gid| js_uint(gid)),
        ),
        None => {
            let (uid_code, uid_out) = run_id(&["-u", "--", &user]);
            let (gid_code, gid_out) = run_id(&["-g", "--", &user]);
            (uid_code == 0 && js_uint(uid_out.trim()) == Some(sudo_uid), if gid_code == 0 { js_uint(gid_out.trim()) } else { None })
        }
    };
    if !uid_matches {
        ctx.sudo_verified = Some(false);
        return;
    }
    ctx.sudo_primary_gid = primary;
    if primary == Some(sudo_gid) {
        ctx.sudo_verified = Some(true);
        return;
    }
    let (code, out) = run_id(&["-G", "--", &user]);
    ctx.sudo_verified = Some(code == 0 && out.split_whitespace().any(|gid| js_uint(gid) == Some(sudo_gid)));
}

fn read_or_blank(path: &str) -> Option<String> {
    match std::fs::read_to_string(path) {
        Ok(text) => Some(text),
        Err(error) if super::is_missing(&error) => Some(String::new()),
        Err(_) => None,
    }
}

fn read_group_facts(ctx: &mut TrustCtx) {
    static COMPAT: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(r"(?m)^[+-]").expect("static regex"));
    static BRACKETS: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(r"\[[^\]]*\]").expect("static regex"));
    static CONTAINER: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r"(?i)docker|kubepods|containerd|libpod").expect("static regex"));
    if !matches!(platform(), "linux" | "wsl") {
        return;
    }
    let containerenv = std::fs::read_to_string("/run/.containerenv").is_ok();
    let cgroup = std::fs::read_to_string("/proc/1/cgroup").is_ok_and(|text| CONTAINER.is_match(&text));
    ctx.container_evidence = Some(containerenv || cgroup);
    let userdb = userdb_extended();
    let group = read_or_blank("/etc/group");
    let passwd = passwd_text(ctx);
    let nsswitch = read_or_blank("/etc/nsswitch.conf");
    let Some(group) = group else {
        ctx.groups = Some(HashMap::new());
        ctx.groups_unverifiable_why = Some("/etc/group could not be read".into());
        return;
    };
    let Some(nsswitch) = nsswitch else {
        ctx.groups = Some(HashMap::new());
        ctx.groups_unverifiable_why = Some("/etc/nsswitch.conf could not be read".into());
        return;
    };
    let compat_files = !COMPAT.is_match(&group) && !COMPAT.is_match(passwd.as_deref().unwrap_or("+"));
    let sources = |database: &str| -> Vec<String> {
        let pattern = regex::Regex::new(&format!(r"(?m)^[ \t]*{database}[ \t]*:[ \t]*([^#\n]*)")).expect("nsswitch pattern");
        let Some(found) = pattern.captures(&nsswitch) else { return Vec::new() };
        BRACKETS
            .replace_all(&found[1], " ")
            .split_whitespace()
            .filter(|source| *source != "files" && !(*source == "compat" && compat_files) && !(*source == "systemd" && !userdb))
            .map(str::to_string)
            .collect()
    };
    let mut group_sources = sources("group");
    group_sources.extend(sources("initgroups"));
    if !group_sources.is_empty() {
        ctx.groups = Some(HashMap::new());
        ctx.groups_unverifiable_why = Some(format!("nsswitch group sources: {}", dedupe(group_sources).join(" ")));
        return;
    }
    let passwd_sources = sources("passwd");
    if !passwd_sources.is_empty() {
        ctx.groups_unverifiable_why = Some(format!("nsswitch passwd sources: {}", dedupe(passwd_sources.clone()).join(" ")));
    }
    let local_passwd = if passwd_sources.is_empty() { passwd.clone() } else { None };
    if passwd.is_none() && ctx.groups_unverifiable_why.is_none() {
        ctx.groups_unverifiable_why = Some("/etc/passwd could not be read".into());
    }
    let mut groups: HashMap<u32, GroupEntry> = HashMap::new();
    let mut order: Vec<u32> = Vec::new();
    for line in group.split('\n') {
        let fields: Vec<&str> = line.split(':').collect();
        let name = fields.first().copied().unwrap_or("");
        let Some(gid) = fields.get(2).and_then(|gid| parse_int(gid)).and_then(|gid| u32::try_from(gid).ok()) else { continue };
        if name.is_empty() {
            continue;
        }
        let members: Vec<String> =
            fields.get(3).copied().unwrap_or("").trim().split(',').map(str::trim).filter(|member| !member.is_empty()).map(str::to_string).collect();
        match groups.get_mut(&gid) {
            None => {
                order.push(gid);
                groups.insert(
                    gid,
                    GroupEntry {
                        name: name.to_string(),
                        members,
                        primary_members: if local_passwd.is_none() { vec!["?".into()] } else { Vec::new() },
                    },
                );
            }
            Some(entry) => {
                entry.members.extend(members);
                if name != entry.name {
                    entry.members.push(format!("(alias {name})"));
                }
            }
        }
    }
    for line in local_passwd.as_deref().unwrap_or("").split('\n') {
        let fields: Vec<&str> = line.split(':').collect();
        let name = fields.first().copied().unwrap_or("");
        let gid = fields.get(3).and_then(|gid| parse_int(gid)).and_then(|gid| u32::try_from(gid).ok());
        if let (false, Some(entry)) = (name.is_empty(), gid.and_then(|gid| groups.get_mut(&gid))) {
            entry.primary_members.push(name.to_string());
        }
    }
    let group_ids: Vec<u32> = order;
    if ctx.groups.is_none() {
        ctx.groups = Some(groups);
    }
    if let Some(text) = local_passwd {
        let rows: Vec<Vec<&str>> = text.split('\n').map(|line| line.split(':').collect::<Vec<_>>()).filter(|fields| fields.len() >= 4).collect();
        ctx.local_uids = Some(rows.iter().filter_map(|fields| js_uint(fields[2])).collect());
        let mut gids: HashSet<u32> = group_ids.into_iter().collect();
        gids.extend(rows.iter().filter_map(|fields| js_uint(fields[3])));
        ctx.local_gids = Some(gids);
    }
}

fn dedupe(items: Vec<String>) -> Vec<String> {
    let mut seen = HashSet::new();
    items.into_iter().filter(|item| seen.insert(item.clone())).collect()
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Finding {
    pub(crate) code: FindingCode,
    pub(crate) message: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FindingCode {
    Symlink,
    ForeignOwner,
    OtherWritable,
    GroupUnverifiable,
}

fn foreign_owner_message(ctx: &TrustCtx) -> String {
    if current_uid() == Some(0) && sudo_invoker(ctx).is_none() && !in_container(ctx) {
        if let Ok(user) = crate::runtime_env::var("SUDO_USER") {
            return format!(
                "is not owned by root, and the sudo invoker {} could not be confirmed on this system (run it as yourself, without sudo)",
                quote_name(&user)
            );
        }
    }
    "is not owned by you".into()
}

#[cfg(unix)]
fn finding(meta: &std::fs::Metadata, ctx: &mut TrustCtx) -> Option<Finding> {
    use std::os::unix::fs::MetadataExt;
    if meta.file_type().is_symlink() {
        return Some(Finding { code: FindingCode::Symlink, message: "is a symlink".into() });
    }
    if !owner_is_user(meta.uid(), ctx) {
        return Some(Finding { code: FindingCode::ForeignOwner, message: foreign_owner_message(ctx) });
    }
    if meta.mode() & 0o002 != 0 {
        return Some(Finding { code: FindingCode::OtherWritable, message: "is writable by other users".into() });
    }
    if meta.mode() & 0o020 != 0 && !group_is_user(meta.gid(), ctx) {
        if let Some(why) = ctx.groups_unverifiable_why.clone().filter(|_| Some(meta.gid()) == primary_gid(ctx)) {
            return Some(Finding {
                code: FindingCode::GroupUnverifiable,
                message: format!("is group-writable, and group membership cannot be verified on this system ({why})"),
            });
        }
        return Some(Finding { code: FindingCode::OtherWritable, message: "is writable by other users".into() });
    }
    None
}

#[cfg(not(unix))]
fn finding(meta: &std::fs::Metadata, _ctx: &mut TrustCtx) -> Option<Finding> {
    meta.file_type().is_symlink().then(|| Finding { code: FindingCode::Symlink, message: "is a symlink".into() })
}

pub(crate) fn reason(path: &Path, ctx: &TrustCtx) -> String {
    ctx.reasons.get(path).cloned().unwrap_or_else(|| NOT_OWNED.to_string())
}

fn refuse(path: &Path, ctx: &mut TrustCtx, why: String) -> bool {
    warn(&format!("plugin eval: not consulting the plugin manifest in {}: {why}", display_path(&path_text(path))));
    ctx.reasons.entry(path.to_path_buf()).or_insert(why);
    false
}

pub(crate) fn in_consent_root(ctx: &TrustCtx, path: &Path) -> bool {
    ctx.consent_root.as_deref().is_some_and(|root| is_within(path, root))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Mode {
    Tree,
    Core,
}

impl Mode {
    fn key(self) -> &'static str {
        match self {
            Mode::Tree => "tree",
            Mode::Core => "core",
        }
    }
}

pub(crate) fn owned_by_user(path: &Path, ctx: &mut TrustCtx, mode: Mode) -> bool {
    if in_consent_root(ctx, path) {
        return true;
    }
    let key = format!("{}:{}", mode.key(), path.display());
    if let Some(verdict) = ctx.verdicts.get(&key) {
        return *verdict;
    }
    let verdict = examine(path, ctx, mode);
    ctx.verdicts.insert(key, verdict);
    verdict
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Expect {
    Dir,
    DirOrAbsent,
    File,
    InTree,
}

fn examine(path: &Path, ctx: &mut TrustCtx, mode: Mode) -> bool {
    if current_uid().is_none() {
        return true;
    }
    load_groups(ctx);
    let core = [(path.to_path_buf(), Expect::Dir), (path.join(".claude-plugin"), Expect::DirOrAbsent)];
    let manifests = [
        (path.join(".claude-plugin").join("plugin.json"), Expect::File),
        (path.join("plugin.json"), Expect::File),
        (path.join("SKILL.md"), Expect::File),
    ];
    if !check_entries(path, &core, ctx, mode) || !check_entries(path, &manifests, ctx, mode) {
        return false;
    }
    if mode == Mode::Core {
        return true;
    }
    match walk_tree(path, ctx) {
        Walk::Problem(problem) => refuse(path, ctx, problem),
        Walk::Entries(entries) => {
            let listed: Vec<(PathBuf, Expect)> = entries.into_iter().map(|entry| (entry, Expect::InTree)).collect();
            check_entries(path, &listed, ctx, mode)
        }
    }
}

fn group_remedy(mode: Mode) -> &'static str {
    match mode {
        Mode::Tree => "chmod -R g-w it, or run from / name the plugin directory",
        Mode::Core => "chmod -R g-w it, or pass --eval-dir to name the directory yourself",
    }
}

fn object_store_parent(git_dir: Option<&Path>, dir: &Path) -> bool {
    let Some(git_dir) = git_dir else { return false };
    let Ok(relative) = dir.strip_prefix(git_dir) else { return false };
    let parts: Vec<String> = relative.components().map(|part| part.as_os_str().to_string_lossy().into_owned()).collect();
    if parts.is_empty() {
        return true;
    }
    parts.len() % 2 == 0 && parts.iter().enumerate().all(|(index, part)| if index % 2 == 0 { part.eq_ignore_ascii_case("modules") } else { !part.is_empty() })
}

fn is_git_name(name: &str) -> bool {
    name.eq_ignore_ascii_case(".git")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum EntryKind {
    Dir,
    Symlink,
    File,
    Other,
    Unknown,
}

pub(crate) fn entry_kind(entry: &std::fs::DirEntry, fallback: EntryKind) -> EntryKind {
    match entry.file_type() {
        Ok(kind) if kind.is_dir() => EntryKind::Dir,
        Ok(kind) if kind.is_symlink() => EntryKind::Symlink,
        Ok(kind) if kind.is_file() => EntryKind::File,
        Ok(_) => EntryKind::Other,
        Err(_) => fallback,
    }
}

enum Walk {
    Problem(String),
    Entries(Vec<PathBuf>),
}

fn walk_tree(root: &Path, ctx: &TrustCtx) -> Walk {
    let budget = format!(
        "its tree cannot be fully examined (a directory is unreadable, or it holds more than {} entries / {TREE_MAX_DEPTH} levels \u{2014} name the plugin directory itself to evaluate it)",
        ctx.tree_max_entries
    );
    let stores = format!(
        "its .git object stores hold more than {OBJECT_STORE_MAX_ENTRIES} entries, nest deeper than {OBJECT_STORE_MAX_DEPTH} levels, or one is unreadable \u{2014} they cannot be fully examined; name the plugin directory itself to evaluate it"
    );
    let mut entries: Vec<PathBuf> = Vec::new();
    let mut store_entries: Vec<PathBuf> = Vec::new();
    let mut git_dir: Option<PathBuf> = None;
    let mut stack: Vec<(PathBuf, usize)> = vec![(root.to_path_buf(), 0)];
    let consented = |path: &Path| in_consent_root(ctx, path);
    while let Some((dir, depth)) = stack.pop() {
        if consented(&dir) {
            continue;
        }
        let listing = match std::fs::read_dir(&dir) {
            Ok(listing) => listing,
            Err(error) => {
                if matches!(errno_code(&error).as_deref(), Some("ENOENT" | "ENOTDIR")) {
                    continue;
                }
                return Walk::Problem(budget);
            }
        };
        for entry in listing {
            let Ok(entry) = entry else { return Walk::Problem(budget) };
            let name = entry.file_name().to_string_lossy().into_owned();
            let path = dir.join(&name);
            if is_git_name(&name) {
                let kind = entry_kind(&entry, EntryKind::Unknown);
                if kind == EntryKind::Unknown {
                    return Walk::Problem(format!(
                        "{} could not be examined (its type could not be read); name the plugin directory itself to evaluate it",
                        display_path(&path_text(&path))
                    ));
                }
                if dir != root || kind != EntryKind::Dir {
                    let what = match kind {
                        EntryKind::Symlink => "a symlinked .git",
                        EntryKind::File => "a gitdir file",
                        EntryKind::Other => "a .git that is not a directory",
                        _ => "a nested .git directory",
                    };
                    return Walk::Problem(format!(
                        "{} \u{2014} the tree contains repository metadata that was not created here ({what}); name the plugin directory itself to evaluate it",
                        display_path(&path_text(&path))
                    ));
                }
                if !consented(&path) {
                    entries.push(path.clone());
                }
                if entries.len() > ctx.tree_max_entries {
                    return Walk::Problem(budget);
                }
                git_dir = Some(path.clone());
                stack.push((path, GIT_DEPTH));
                continue;
            }
            let is_dir = entry_kind(&entry, EntryKind::Dir) == EntryKind::Dir;
            if depth >= GIT_DEPTH && matches!(name.to_lowercase().as_str(), "objects" | "lfs") && object_store_parent(git_dir.as_deref(), &dir) && is_dir {
                store_entries.push(path.clone());
                if store_entries.len() > OBJECT_STORE_MAX_ENTRIES {
                    return Walk::Problem(stores);
                }
                let mut inner: Vec<(PathBuf, usize)> = vec![(path, 1)];
                while let Some((store_dir, store_depth)) = inner.pop() {
                    let listing = match std::fs::read_dir(&store_dir) {
                        Ok(listing) => listing,
                        Err(error) => {
                            if matches!(errno_code(&error).as_deref(), Some("ENOENT" | "ENOTDIR")) {
                                continue;
                            }
                            return Walk::Problem(stores);
                        }
                    };
                    for item in listing {
                        let Ok(item) = item else { return Walk::Problem(stores) };
                        let item_name = item.file_name().to_string_lossy().into_owned();
                        let item_path = store_dir.join(&item_name);
                        if is_git_name(&item_name) {
                            return Walk::Problem(format!(
                                "{} \u{2014} the tree contains repository metadata that was not created here (a .git inside an object store); name the plugin directory itself to evaluate it",
                                display_path(&path_text(&item_path))
                            ));
                        }
                        store_entries.push(item_path.clone());
                        if store_entries.len() > OBJECT_STORE_MAX_ENTRIES {
                            return Walk::Problem(stores);
                        }
                        if entry_kind(&item, EntryKind::Dir) == EntryKind::Dir {
                            if store_depth + 1 > OBJECT_STORE_MAX_DEPTH {
                                return Walk::Problem(stores);
                            }
                            inner.push((item_path, store_depth + 1));
                        }
                    }
                }
                continue;
            }
            if !consented(&path) {
                entries.push(path.clone());
            }
            if entries.len() > ctx.tree_max_entries {
                return Walk::Problem(budget);
            }
            if !consented(&path) && is_dir {
                let limit = if depth >= GIT_DEPTH { GIT_MAX_DEPTH } else { TREE_MAX_DEPTH };
                if depth + 1 > limit {
                    return Walk::Problem(if depth >= GIT_DEPTH {
                        format!(
                            "a .git directory in its tree nests deeper than {} levels \u{2014} it cannot be fully examined; name the plugin directory itself to evaluate it",
                            GIT_MAX_DEPTH - GIT_DEPTH
                        )
                    } else {
                        budget
                    });
                }
                stack.push((path, depth + 1));
            }
        }
    }
    entries.extend(store_entries);
    Walk::Entries(entries)
}

fn check_entries(root: &Path, list: &[(PathBuf, Expect)], ctx: &mut TrustCtx, mode: Mode) -> bool {
    for (path, expect) in list {
        let meta = match std::fs::symlink_metadata(path) {
            Ok(meta) => meta,
            Err(error) => {
                let code = errno_code(&error);
                if matches!(code.as_deref(), Some("ENOENT" | "ENOTDIR")) {
                    continue;
                }
                let why = format!("{} could not be examined ({})", display_path(&path_text(path)), code.as_deref().unwrap_or("unknown error"));
                return refuse(root, ctx, why);
            }
        };
        let kind = meta.file_type();
        if *expect == Expect::DirOrAbsent && !kind.is_dir() && !kind.is_symlink() {
            continue;
        }
        let wrong_kind = (*expect == Expect::Dir && !kind.is_dir() && !kind.is_symlink())
            || (*expect == Expect::File && !kind.is_file() && !kind.is_symlink());
        let hard_linked = *expect == Expect::File && kind.is_file() && link_count(&meta) > 1;
        let found = if wrong_kind || hard_linked { None } else { mode_finding(&meta, path, ctx, root) };
        let mut problem = if wrong_kind {
            Some(format!("is not a regular {}", if *expect == Expect::File { "file" } else { "directory" }))
        } else if hard_linked {
            Some("is hard-linked elsewhere".to_string())
        } else {
            found.as_ref().map(|found| found.message.clone())
        };
        if found.as_ref().is_some_and(|found| found.code == FindingCode::Symlink) && *expect == Expect::InTree {
            problem = in_tree_link_problem(path, root, ctx);
        }
        if let Some(problem) = problem {
            let remedy = if found.as_ref().is_some_and(|found| found.code == FindingCode::GroupUnverifiable) {
                format!(" \u{2014} {}", group_remedy(mode))
            } else {
                String::new()
            };
            return refuse(root, ctx, format!("{} {problem}{remedy}", display_path(&path_text(path))));
        }
    }
    true
}

#[cfg(unix)]
fn link_count(meta: &std::fs::Metadata) -> u64 {
    use std::os::unix::fs::MetadataExt;
    meta.nlink()
}

#[cfg(not(unix))]
fn link_count(_meta: &std::fs::Metadata) -> u64 {
    1
}

fn root_realpath(root: &Path, ctx: &mut TrustCtx) -> Result<PathBuf, Option<String>> {
    ctx.root_realpaths
        .entry(root.to_path_buf())
        .or_insert_with(|| crate::platform::canonicalize(root).map_err(|error| errno_code(&error)))
        .clone()
}

fn in_tree_link_problem(link: &Path, root: &Path, ctx: &mut TrustCtx) -> Option<String> {
    let through_git = |base: &Path, path: &Path| {
        is_within(path, base)
            && path.strip_prefix(base).is_ok_and(|relative| relative.components().any(|part| is_git_name(&part.as_os_str().to_string_lossy())))
    };
    if through_git(root, link) {
        return Some("is a symlink inside repository metadata".into());
    }
    let relative = link.strip_prefix(root).map(path_text).unwrap_or_default();
    if let Err(refusal) = vet_repo_path(root, &relative, "in-tree link", &[]) {
        return Some(format!("is a symlink that is refused: {}", refusal.message));
    }
    let target = match std::fs::read_link(link) {
        Ok(target) => target,
        Err(error) => return Some(format!("is a symlink that could not be read ({})", errno_code(&error).as_deref().unwrap_or("unknown error"))),
    };
    let leaves = "is a symlink that leaves the plugin tree (this plugin was not named, so only its own examined entries may load)";
    if crate::platform::is_absolute(&target) {
        return Some("is an absolute symlink (this plugin was not named, so only relative links inside its own tree may load)".into());
    }
    let mut at = link.parent().map(Path::to_path_buf).unwrap_or_default();
    for segment in path_text(&target).split('/').filter(|segment| !segment.is_empty()) {
        at = resolve_lexically(&at, segment);
        if at != root && !strictly_inside(root, &at) {
            return Some(if strictly_inside(&at, root) { "is a symlink that routes above the plugin directory".into() } else { leaves.into() });
        }
    }
    if at == root {
        return Some("is a symlink to the plugin directory itself".into());
    }
    let real = match crate::platform::canonicalize(link) {
        Ok(real) => real,
        Err(error) => {
            return Some(format!("is a symlink whose target could not be resolved ({})", errno_code(&error).as_deref().unwrap_or("unknown error")))
        }
    };
    let real_root = match root_realpath(root, ctx) {
        Ok(real_root) => real_root,
        Err(code) => return Some(format!("is a symlink whose tree root could not be resolved ({})", code.as_deref().unwrap_or("unknown error"))),
    };
    if real == real_root || strictly_inside(&real, &real_root) {
        return Some("is a symlink to the plugin directory or one above it".into());
    }
    if !strictly_inside(&real_root, &real) {
        return Some(leaves.into());
    }
    let real_dir = match crate::platform::canonicalize(link.parent().unwrap_or(link)) {
        Ok(real_dir) => real_dir,
        Err(error) => {
            return Some(format!("is a symlink whose directory could not be resolved ({})", errno_code(&error).as_deref().unwrap_or("unknown error")))
        }
    };
    if real == real_dir || strictly_inside(&real, &real_dir) {
        return Some("is a symlink to its own directory or one above it".into());
    }
    if through_git(&real_root, &real) {
        return Some("is a symlink into repository metadata".into());
    }
    None
}

fn mode_finding(meta: &std::fs::Metadata, path: &Path, ctx: &mut TrustCtx, root: &Path) -> Option<Finding> {
    load_groups(ctx);
    let found = finding(meta, ctx)?;
    if matches!(found.code, FindingCode::OtherWritable | FindingCode::GroupUnverifiable) && !modes_probe(path, ctx, Some(root), Some(meta)) {
        return None;
    }
    Some(found)
}

pub(crate) fn ownership_problem(meta: &std::fs::Metadata, path: &Path, ctx: &mut TrustCtx, base: &Path) -> Option<String> {
    mode_finding(meta, path, ctx, base).map(|found| found.message)
}

pub(crate) fn modes_bind(path: &Path, ctx: &mut TrustCtx) -> bool {
    current_uid().is_some() && modes_probe(path, ctx, None, None)
}

#[cfg(unix)]
fn modes_probe(path: &Path, ctx: &mut TrustCtx, dir_hint: Option<&Path>, meta: Option<&std::fs::Metadata>) -> bool {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let meta = match meta {
        Some(meta) => meta.clone(),
        None => match std::fs::symlink_metadata(path) {
            Ok(meta) => meta,
            Err(_) => return true,
        },
    };
    let device = meta.dev();
    if let Some(verdict) = ctx.modes_by_device.get(&device) {
        return *verdict;
    }
    let uid = current_uid();
    let probe_parent = dir_hint
        .map(Path::to_path_buf)
        .unwrap_or_else(|| if meta.is_dir() { path.to_path_buf() } else { path.parent().map(Path::to_path_buf).unwrap_or_default() });
    let tmp = crate::runtime_env::temp_dir();
    if ctx.tmpdir_device.is_none() {
        ctx.tmpdir_device = Some(std::fs::symlink_metadata(&tmp).ok().map(|meta| meta.dev()));
    }
    let candidates = if ctx.tmpdir_device == Some(Some(device)) { vec![tmp, probe_parent] } else { vec![probe_parent] };
    for parent in candidates {
        let made = make_temp_dir(&parent, MODE_PROBE_PREFIX);
        let outcome = made.as_ref().ok().and_then(|dir| {
            let handle = open_dir_nofollow(dir).ok()?;
            let stat = handle.metadata().ok()?;
            if stat.dev() != device {
                return None;
            }
            if uid.is_some_and(|uid| stat.uid() != uid) {
                return Some(true);
            }
            handle.set_permissions(std::fs::Permissions::from_mode(0o700)).ok()?;
            let after = handle.metadata().ok()?;
            Some(after.mode() & 0o002 == 0)
        });
        if let Ok(dir) = &made {
            let _ = std::fs::remove_dir(dir);
        }
        if ctx.swept_probe_parents.insert(parent.clone()) {
            sweep_mode_probes(&parent);
        }
        if let Some(verdict) = outcome {
            ctx.modes_by_device.insert(device, verdict);
            return verdict;
        }
    }
    ctx.modes_by_device.insert(device, true);
    true
}

#[cfg(not(unix))]
fn modes_probe(_path: &Path, _ctx: &mut TrustCtx, _dir_hint: Option<&Path>, _meta: Option<&std::fs::Metadata>) -> bool {
    true
}

fn sweep_mode_probes(parent: &Path) {
    let Ok(listing) = std::fs::read_dir(parent) else { return };
    let now = std::time::SystemTime::now();
    for entry in listing.flatten() {
        if !entry.file_name().to_string_lossy().starts_with(MODE_PROBE_PREFIX) {
            continue;
        }
        let path = entry.path();
        let stale = std::fs::symlink_metadata(&path)
            .ok()
            .and_then(|meta| meta.modified().ok())
            .and_then(|modified| now.duration_since(modified).ok())
            .is_some_and(|age| age.as_millis() > MODE_PROBE_STALE_MS);
        if stale {
            let _ = std::fs::remove_dir(&path);
        }
    }
}

#[cfg(unix)]
pub(crate) fn make_temp_dir(parent: &Path, prefix: &str) -> std::io::Result<PathBuf> {
    use std::os::unix::ffi::OsStrExt;
    let template = parent.join(format!("{prefix}XXXXXX"));
    let mut bytes = template.as_os_str().as_bytes().to_vec();
    bytes.push(0);
    // SAFETY: `bytes` is a NUL-terminated, writable template.
    let made = unsafe { libc::mkdtemp(bytes.as_mut_ptr().cast()) };
    if made.is_null() {
        return Err(std::io::Error::last_os_error());
    }
    bytes.pop();
    Ok(PathBuf::from(std::ffi::OsStr::from_bytes(&bytes)))
}

#[cfg(not(unix))]
pub(crate) fn make_temp_dir(parent: &Path, prefix: &str) -> std::io::Result<PathBuf> {
    for attempt in 0..100u32 {
        let candidate = parent.join(format!("{prefix}{:06}", (std::process::id() ^ attempt) % 1_000_000));
        match std::fs::create_dir(&candidate) {
            Ok(()) => return Ok(candidate),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    }
    Err(std::io::Error::from(std::io::ErrorKind::AlreadyExists))
}

#[cfg(unix)]
pub(crate) fn open_dir_nofollow(dir: &Path) -> std::io::Result<std::fs::File> {
    use crate::platform::OpenOptionsExt;
    std::fs::OpenOptions::new().read(true).custom_flags(crate::platform::O_DIRECTORY | crate::platform::O_NOFOLLOW).open(dir)
}

#[cfg(unix)]
pub(crate) fn restore_owner_access(dir: &Path, harness_owned: bool) {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    if platform() == "windows" {
        return;
    }
    let may_chmod = harness_owned || matches!(platform(), "linux" | "wsl");
    let children: Vec<String> = (|| -> Option<Vec<String>> {
        let first = std::fs::symlink_metadata(dir).ok()?;
        if !first.is_dir() || first.file_type().is_symlink() {
            return None;
        }
        let same = |meta: &std::fs::Metadata| meta.ino() == first.ino() && meta.dev() == first.dev();
        if first.mode() & 0o700 != 0o700 {
            if !may_chmod {
                return None;
            }
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)).ok()?;
            if !same(&std::fs::symlink_metadata(dir).ok()?) {
                return None;
            }
        }
        if crate::platform::canonicalize(dir).ok()? != dir {
            return None;
        }
        let handle = open_dir_nofollow(dir).ok()?;
        if !same(&handle.metadata().ok()?) {
            return None;
        }
        handle.set_permissions(std::fs::Permissions::from_mode(0o700)).ok()?;
        let names: Vec<String> = std::fs::read_dir(dir)
            .ok()?
            .flatten()
            .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect();
        if !same(&std::fs::symlink_metadata(dir).ok()?) {
            return None;
        }
        Some(names)
    })()
    .unwrap_or_default();
    for name in children {
        restore_owner_access(&dir.join(name), harness_owned);
    }
}

#[cfg(not(unix))]
pub(crate) fn restore_owner_access(_dir: &Path, _harness_owned: bool) {}

pub(crate) const TRUST_FLAG: &str = "--trust-plugin";

pub(crate) fn can_prompt(json: bool) -> bool {
    use std::io::IsTerminal;
    std::io::stdin().is_terminal() && std::io::stdout().is_terminal() && !json
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TrustSource {
    Installed,
    Folder,
    Flag,
    Gate,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TrustRefusal {
    Declined,
    NoPrompt,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Trust {
    pub(crate) trusted: bool,
    pub(crate) source: Option<TrustSource>,
    pub(crate) reason: Option<TrustRefusal>,
    pub(crate) message: Option<String>,
}

pub(crate) struct TrustRequest<'a> {
    pub(crate) plugin_dir: &'a Path,
    pub(crate) installed_plugin_id: Option<&'a str>,
    pub(crate) trust_plugin_flag: bool,
    pub(crate) can_prompt: bool,
}

pub(crate) fn trusted(request: TrustRequest<'_>) -> Trust {
    trusted_with(request, &mut |question, preamble| ask_yes_no(question, preamble))
}

const ANSWER_GRACE: std::time::Duration = std::time::Duration::from_millis(250);
const MAX_REASKS: u32 = 5;
const TOO_QUICK: &str = "That answer arrived too quickly after the question to count. Please answer again.";

fn ask_yes_no(question: &str, preamble: &str) -> bool {
    use std::io::BufRead;
    use std::sync::mpsc;
    use std::time::Instant;
    crate::early_input::hand_over();
    let (tx, rx) = mpsc::channel::<Option<String>>();
    std::thread::spawn(move || {
        let stdin = std::io::stdin();
        let mut lock = stdin.lock();
        loop {
            let mut line = String::new();
            match lock.read_line(&mut line) {
                Ok(0) | Err(_) => {
                    let _ = tx.send(None);
                    return;
                }
                Ok(_) => {
                    if tx.send(Some(line)).is_err() {
                        return;
                    }
                }
            }
        }
    });
    let until = Instant::now() + ANSWER_GRACE;
    while let Some(left) = until.checked_duration_since(Instant::now()) {
        match rx.recv_timeout(left) {
            Ok(Some(_)) => {}
            Ok(None) | Err(mpsc::RecvTimeoutError::Disconnected) => return false,
            Err(mpsc::RecvTimeoutError::Timeout) => break,
        }
    }
    let mut reasks = 0;
    loop {
        let asked = Instant::now();
        {
            let mut out = std::io::stdout().lock();
            let _ = write!(out, "{question} [y/N] ");
            let _ = out.flush();
        }
        let Some(line) = rx.recv().ok().flatten() else { return false };
        if asked.elapsed() < ANSWER_GRACE {
            reasks += 1;
            if reasks > MAX_REASKS {
                return false;
            }
            let _ = writeln!(std::io::stdout().lock(), "{preamble}{TOO_QUICK}");
            continue;
        }
        let answer = line.trim().to_lowercase();
        return answer == "y" || answer == "yes";
    }
}

fn granted(source: TrustSource) -> Trust {
    Trust { trusted: true, source: Some(source), reason: None, message: None }
}

fn trusted_with(request: TrustRequest<'_>, ask: &mut dyn FnMut(&str, &str) -> bool) -> Trust {
    let dir = request.plugin_dir;
    if request.installed_plugin_id.is_some() {
        return granted(TrustSource::Installed);
    }
    if crate::config::persisted_project_trust(dir) {
        return granted(TrustSource::Folder);
    }
    if request.trust_plugin_flag {
        return granted(TrustSource::Flag);
    }
    let shown = display_quoted(&path_text(dir));
    if !request.can_prompt {
        return Trust {
            trusted: false,
            source: None,
            reason: Some(TrustRefusal::NoPrompt),
            message: Some(format!(
                "Error: {shown} is not a trusted plugin directory, and this run cannot stop to ask you about it (no interactive terminal, or --json / CI). `claude plugin eval` loads the plugin and runs its eval suite on this machine as you - only evaluate plugins you trust. Run it once in a terminal to trust this directory, or pass {TRUST_FLAG} to assert that you trust this plugin's code and eval suite (e.g. in CI)."
            )),
        };
    }
    let repository = crate::config::repository_folder(dir).filter(|repository| repository != dir);
    let mut preamble = format!(
        "\n`claude plugin eval` loads this plugin (its skills, hooks and MCP servers) and runs its eval suite - prompts and graders; scaffold scripts only with --scaffold - on this machine, as you. The run is sandboxed where the platform supports it, which limits what a malicious plugin can reach but is not a guarantee against one. A plugin's own suite passing says nothing about whether the plugin is safe.\n  Plugin directory: {shown}\n"
    );
    if let Some(repository) = repository {
        preamble.push_str(&format!("  Trusting it marks the whole repository as trusted: {}\n", display_quoted(&path_text(&repository))));
    }
    preamble.push_str("Only evaluate plugins you trust.\n");
    {
        let mut out = std::io::stdout().lock();
        let _ = out.write_all(preamble.as_bytes());
        let _ = out.flush();
    }
    if !ask("Trust this plugin directory?", &preamble) {
        return Trust {
            trusted: false,
            source: None,
            reason: Some(TrustRefusal::Declined),
            message: Some(format!("Not trusted - nothing from {shown} was loaded or run.")),
        };
    }
    persist_trust(dir);
    granted(TrustSource::Gate)
}

fn persist_trust(dir: &Path) {
    let home = crate::platform::home_dir().and_then(|home| crate::platform::canonicalize(home).ok());
    let resolved = crate::platform::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
    if home.is_some_and(|home| home == resolved) {
        crate::config::trust_session();
        return;
    }
    crate::config::trust_project(dir);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let base = std::env::temp_dir().join(format!("evalb-trust-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        crate::platform::canonicalize(&base).unwrap()
    }

    #[test]
    fn display_path_escapes_outside_printable_ascii() {
        assert_eq!(display_path("/tmp/caf\u{e9}"), "/tmp/caf\\u00e9");
        assert_eq!(display_path("/tmp/a\\u0041"), "/tmp/a\\u005cu0041");
        assert_eq!(display_path("/tmp/\u{1F600}"), "/tmp/\\ud83d\\ude00");
        assert_eq!(display_quoted("/tmp/x  "), "/tmp/x\\u{20}\\u{20}");
    }

    #[test]
    fn flag_and_refusal_messages() {
        let dir = scratch("flag");
        let trust = trusted_with(
            TrustRequest { plugin_dir: &dir, installed_plugin_id: Some("p@m"), trust_plugin_flag: false, can_prompt: false },
            &mut |_, _| unreachable!(),
        );
        assert_eq!(trust.source, Some(TrustSource::Installed));
        let flagged = trusted_with(
            TrustRequest { plugin_dir: &dir, installed_plugin_id: None, trust_plugin_flag: true, can_prompt: false },
            &mut |_, _| unreachable!(),
        );
        assert_eq!(flagged.source, Some(TrustSource::Flag));
        let refused = trusted_with(
            TrustRequest { plugin_dir: &dir, installed_plugin_id: None, trust_plugin_flag: false, can_prompt: false },
            &mut |_, _| unreachable!(),
        );
        assert!(!refused.trusted);
        assert_eq!(refused.reason, Some(TrustRefusal::NoPrompt));
        assert_eq!(
            refused.message.unwrap(),
            format!("Error: {} is not a trusted plugin directory, and this run cannot stop to ask you about it (no interactive terminal, or --json / CI). `claude plugin eval` loads the plugin and runs its eval suite on this machine as you - only evaluate plugins you trust. Run it once in a terminal to trust this directory, or pass --trust-plugin to assert that you trust this plugin's code and eval suite (e.g. in CI).", dir.display())
        );
        let declined = trusted_with(
            TrustRequest { plugin_dir: &dir, installed_plugin_id: None, trust_plugin_flag: false, can_prompt: true },
            &mut |question, preamble| {
                assert_eq!(question, "Trust this plugin directory?");
                assert!(preamble.ends_with("Only evaluate plugins you trust.\n"));
                false
            },
        );
        assert_eq!(declined.message.unwrap(), format!("Not trusted - nothing from {} was loaded or run.", dir.display()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn owned_tree_passes_and_problems_are_recorded() {
        use std::os::unix::fs::PermissionsExt;
        use std::os::unix::fs::DirBuilderExt;
        let dir = scratch("owned");
        crate::platform::set_mode(&dir, 0o700).unwrap();
        let mut dirs = std::fs::DirBuilder::new();
        dirs.recursive(true).mode(0o700);
        dirs.create(dir.join(".claude-plugin")).unwrap();
        dirs.create(dir.join("skills/a")).unwrap();
        for (name, text) in [(".claude-plugin/plugin.json", "{}"), ("skills/a/SKILL.md", "x")] {
            let path = dir.join(name);
            std::fs::write(&path, text).unwrap();
            crate::platform::set_mode(&path, 0o600).unwrap();
        }
        let mut ctx = TrustCtx::with_groups(HashMap::new());
        assert!(owned_by_user(&dir, &mut ctx, Mode::Tree));

        crate::platform::symlink("/etc/hosts", dir.join("skills/a/hosts")).unwrap();
        let mut ctx = TrustCtx::with_groups(HashMap::new());
        assert!(!owned_by_user(&dir, &mut ctx, Mode::Tree));
        assert_eq!(
            reason(&dir, &ctx),
            format!("{}/skills/a/hosts is an absolute symlink (this plugin was not named, so only relative links inside its own tree may load)", dir.display())
        );
        assert!(owned_by_user(&dir, &mut ctx, Mode::Core));
        std::fs::remove_file(dir.join("skills/a/hosts")).unwrap();

        crate::platform::symlink(".", dir.join("skills/a/self")).unwrap();
        let mut ctx = TrustCtx::with_groups(HashMap::new());
        assert!(!owned_by_user(&dir, &mut ctx, Mode::Tree));
        assert!(reason(&dir, &ctx).ends_with("skills/a/self is a symlink to its own directory or one above it"));
        std::fs::remove_file(dir.join("skills/a/self")).unwrap();

        dirs.create(dir.join("skills/.git")).unwrap();
        let mut ctx = TrustCtx::with_groups(HashMap::new());
        assert!(!owned_by_user(&dir, &mut ctx, Mode::Tree));
        assert_eq!(
            reason(&dir, &ctx),
            format!("{}/skills/.git \u{2014} the tree contains repository metadata that was not created here (a nested .git directory); name the plugin directory itself to evaluate it", dir.display())
        );
        std::fs::remove_dir_all(dir.join("skills/.git")).unwrap();

        let mut ctx = TrustCtx::with_groups(HashMap::new());
        ctx.tree_max_entries = 2;
        assert!(!owned_by_user(&dir, &mut ctx, Mode::Tree));
        assert_eq!(reason(&dir, &ctx), "its tree cannot be fully examined (a directory is unreadable, or it holds more than 2 entries / 12 levels \u{2014} name the plugin directory itself to evaluate it)");

        std::fs::set_permissions(dir.join(".claude-plugin/plugin.json"), std::fs::Permissions::from_mode(0o646)).unwrap();
        let mut ctx = TrustCtx::with_groups(HashMap::new());
        if modes_bind(&dir, &mut ctx) {
            assert!(!owned_by_user(&dir, &mut ctx, Mode::Core));
            assert_eq!(reason(&dir, &ctx), format!("{}/.claude-plugin/plugin.json is writable by other users", dir.display()));
        }
        let mut ctx = TrustCtx::with_groups(HashMap::new());
        ctx.consent_root = Some(dir.clone());
        assert!(owned_by_user(&dir, &mut ctx, Mode::Tree));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn object_store_parent_matches_modules_pairs() {
        let git = Path::new("/p/.git");
        assert!(object_store_parent(Some(git), Path::new("/p/.git")));
        assert!(object_store_parent(Some(git), Path::new("/p/.git/modules/sub")));
        assert!(!object_store_parent(Some(git), Path::new("/p/.git/modules")));
        assert!(!object_store_parent(Some(git), Path::new("/p/.git/other/sub")));
        assert!(!object_store_parent(None, Path::new("/p/.git")));
    }

    #[test]
    fn private_group_needs_sole_member() {
        let mut groups = HashMap::new();
        groups.insert(1000, GroupEntry { name: "me".into(), members: vec![], primary_members: vec!["me".into()] });
        groups.insert(1001, GroupEntry { name: "you".into(), members: vec!["me".into()], primary_members: vec![] });
        let ctx = TrustCtx::with_groups(groups);
        assert!(private_group(&ctx, 1000, 1000, Some("me")));
        assert!(!private_group(&ctx, 1000, 1001, Some("me")));
        assert!(!private_group(&ctx, 1001, 1001, Some("you")));
    }
}
