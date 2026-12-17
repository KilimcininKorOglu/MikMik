use std::collections::HashSet;
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};

use serde_json::{json, Map, Value};

use super::case::{Case, GraderKind};
use super::run::Sandbox;
use super::{errno_code, quote_name, resolve_lexically, strictly_inside, vet_repo_path, Refusal};
use crate::editor_permissions::parse_rule;
use crate::terminal_io::platform;

pub(crate) const READ_TOOLS: [&str; 4] = ["Read", "Glob", "Grep", "LSP"];
pub(crate) const EDIT_TOOLS: [&str; 3] = ["Write", "Edit", "NotebookEdit"];
pub(crate) const SHELL_TOOLS: [&str; 2] = ["Bash", "PowerShell"];
pub(crate) const NEVER_TOOLS: [&str; 3] = ["Monitor", "EnterWorktree", "ExitWorktree"];
const ALWAYS_WITHHELD: [&str; 3] = ["WaitForMcpServers", "RefreshMcpTools", "ToolSearch"];
pub(crate) const UNGATED_TOOLS: [&str; 13] = [
    "Read", "Glob", "Grep", "NotebookRead", "Skill", "AskUserQuestion", "TaskCreate", "TaskGet", "TaskList", "TaskUpdate",
    "TaskStop", "Agent", "TodoWrite",
];
const GET_TASK: &str = "GetTask";
const WEB_FETCH: &str = "WebFetch";
pub(crate) const ARTIFACT_TOOL: &str = "Artifact";
const ARTIFACT_SERVER: &str = "claude-artifacts";
const DELIMITER: char = if cfg!(windows) { ';' } else { ':' };
pub(crate) const ARTIFACT_PUBLISH_TOOLS: [&str; 4] = ["publish_version", "edit_version", "publish_files", "create_from_type"];
const ARTIFACT_READ_TOOLS: [&str; 7] = ["guide", "get_artifact", "read_artifact", "list_artifacts", "list_files", "read_file", "list_types"];

pub(crate) const PUBLISH_DIR: &str = ".eval-artifacts";
pub(crate) const PROC_DENY: &str = "Read(//proc/**)";

struct RegistryTool {
    name: &'static str,
    underlying: Option<&'static str>,
    family: Option<&'static str>,
    hidden: bool,
}

const fn tool(name: &'static str) -> RegistryTool {
    RegistryTool { name, underlying: None, family: None, hidden: false }
}

const REGISTRY: &[RegistryTool] = &[
    tool("Agent"),
    tool("AskUserQuestion"),
    tool("Bash"),
    tool("CronCreate"),
    tool("CronDelete"),
    tool("CronList"),
    tool("Edit"),
    RegistryTool { name: "EndConversation", underlying: None, family: None, hidden: true },
    tool("EnterPlanMode"),
    tool("EnterWorktree"),
    tool("ExitPlanMode"),
    tool("ExitWorktree"),
    tool("Glob"),
    tool("Grep"),
    tool("ListMcpResourcesTool"),
    tool("LSP"),
    tool("Monitor"),
    tool("NotebookEdit"),
    tool("PushNotification"),
    tool("Read"),
    tool("ReadMcpResourceTool"),
    tool("RemoteTrigger"),
    tool("ScheduleWakeup"),
    tool("SendMessage"),
    tool("Skill"),
    tool("TaskCreate"),
    tool("TaskGet"),
    tool("TaskList"),
    tool("TaskOutput"),
    tool("TaskStop"),
    tool("TaskUpdate"),
    tool("TodoWrite"),
    tool("ToolSearch"),
    tool("WebFetch"),
    tool("WebSearch"),
    tool("Write"),
    tool(ARTIFACT_TOOL),
    RegistryTool { name: "ArtifactCheck", underlying: None, family: Some(ARTIFACT_TOOL), hidden: false },
];

fn dedup(items: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut seen = HashSet::new();
    items.into_iter().filter(|item| seen.insert(item.clone())).collect()
}

fn dedup_paths(items: impl IntoIterator<Item = PathBuf>) -> Vec<PathBuf> {
    let mut seen = HashSet::new();
    items.into_iter().filter(|item| seen.insert(item.clone())).collect()
}

pub(crate) fn split_rules(entries: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    for entry in entries.iter().filter(|entry| !entry.is_empty()) {
        let mut rule = String::new();
        let mut inside = false;
        let flush = |rule: &mut String, out: &mut Vec<String>| {
            if !rule.trim().is_empty() {
                out.push(rule.trim().to_string());
            }
            rule.clear();
        };
        for ch in entry.chars() {
            match ch {
                '(' => {
                    inside = true;
                    rule.push(ch);
                }
                ')' => {
                    inside = false;
                    rule.push(ch);
                }
                ',' | ' ' if inside => rule.push(ch),
                ',' => flush(&mut rule, &mut out),
                ' ' => {
                    if !rule.trim().is_empty() {
                        flush(&mut rule, &mut out);
                    }
                }
                _ => {
                    if !rule.is_empty() || !ch.is_whitespace() {
                        rule.push(ch);
                    }
                }
            }
        }
        if !rule.trim().is_empty() {
            out.push(rule.trim().to_string());
        }
    }
    out
}

pub(crate) fn rule_tool(rule: &str) -> String {
    parse_rule(rule).tool
}

fn mcp_parts(name: &str) -> Option<(&str, Option<&str>)> {
    let rest = name.strip_prefix("mcp__")?;
    match rest.find("__") {
        None => (!rest.is_empty()).then_some((rest, None)),
        Some(0) => None,
        Some(at) => Some((&rest[..at], Some(&rest[at + 2..]))),
    }
}

fn glob_matches(pattern: &str, text: &str) -> bool {
    let parts: Vec<&str> = pattern.split('*').collect();
    if parts.len() == 1 {
        return pattern == text;
    }
    let (head, tail) = (parts[0], parts[parts.len() - 1]);
    if text.len() < head.len() + tail.len() || !text.starts_with(head) || !text.ends_with(tail) {
        return false;
    }
    let mut at = head.len();
    let end = text.len() - tail.len();
    for middle in parts[1..parts.len() - 1].iter().filter(|part| !part.is_empty()) {
        match text[at..end].find(middle) {
            Some(found) => at += found + middle.len(),
            None => return false,
        }
    }
    true
}

fn mcp_rule_covers(rule: &str, name: &str) -> bool {
    let (Some((server, tool)), Some((name_server, name_tool))) = (mcp_parts(rule), mcp_parts(name)) else { return false };
    if server != name_server {
        return false;
    }
    match tool {
        None | Some("*") => true,
        Some(pattern) if pattern.contains('*') => name_tool.is_some_and(|name_tool| glob_matches(pattern, name_tool)),
        Some(_) => false,
    }
}

fn grantable(rule: &str) -> bool {
    let parsed = parse_rule(rule);
    let wildcard_ok = !parsed.tool.contains('*') || mcp_parts(&parsed.tool).is_some_and(|(server, _)| !server.contains('*'));
    !parsed.tool.contains(['(', ')']) && wildcard_ok && (parsed.content.is_none() || mcp_parts(&parsed.tool).is_none())
}

fn grant_covers(grant: &crate::editor_permissions::RuleValue, rule: &crate::editor_permissions::RuleValue) -> bool {
    if mcp_rule_covers(&grant.tool, &rule.tool) {
        return true;
    }
    if grant.tool != rule.tool {
        return false;
    }
    grant.content.is_none() || rule.content.is_none() || grant.content == rule.content
}

pub(crate) fn artifact_server_tools(tools: &[&str]) -> Vec<String> {
    tools.iter().map(|tool| format!("mcp__{ARTIFACT_SERVER}__{tool}")).collect()
}

#[derive(Clone, Debug, Default)]
pub(crate) struct GrantOptions {
    pub(crate) artifact_publish_granted: bool,
    pub(crate) mocked_tools: Vec<String>,
    pub(crate) disallowed_tools: Vec<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Grants {
    pub(crate) allowed: Vec<String>,
    pub(crate) denied: Vec<String>,
}

pub(crate) fn resolve_grants(case_allowed: &[String], operator: &[String], opts: &GrantOptions) -> Grants {
    let mut allowed: Vec<String> = Vec::new();
    let mut denied: Vec<String> = Vec::new();
    let mut grants = Vec::new();
    for entry in operator {
        let rules = split_rules(std::slice::from_ref(entry));
        if rules.is_empty() {
            continue;
        }
        if rules.iter().all(|rule| grantable(rule)) {
            for rule in rules {
                if NEVER_TOOLS.contains(&rule_tool(&rule).as_str()) {
                    denied.push(rule);
                } else {
                    grants.push(parse_rule(&rule));
                    allowed.push(rule);
                }
            }
        } else {
            denied.push(entry.clone());
        }
    }
    if opts.artifact_publish_granted {
        allowed.push(ARTIFACT_TOOL.to_string());
        grants.push(parse_rule(ARTIFACT_TOOL));
        let tools: Vec<&str> = ARTIFACT_PUBLISH_TOOLS.iter().chain(ARTIFACT_READ_TOOLS.iter()).copied().collect();
        for name in artifact_server_tools(&tools) {
            grants.push(parse_rule(&name));
            allowed.push(name);
        }
    }
    for name in &opts.mocked_tools {
        grants.push(parse_rule(name));
        allowed.push(name.clone());
    }
    for rule in split_rules(&[case_allowed.join(",")]) {
        if !grantable(&rule) {
            denied.push(rule);
            continue;
        }
        let parsed = parse_rule(&rule);
        let scoped = READ_TOOLS.contains(&parsed.tool.as_str()) || EDIT_TOOLS.contains(&parsed.tool.as_str());
        if scoped
            && parsed.content.as_deref().is_some_and(|content| !relative_rule_content(content))
            && !grants.iter().any(|grant| grant.tool == parsed.tool && grant.content == parsed.content)
        {
            denied.push(rule);
        } else if UNGATED_TOOLS.contains(&parsed.tool.as_str()) {
            allowed.push(rule);
        } else if !grants.iter().any(|grant| grant_covers(grant, &parsed)) {
            denied.push(rule);
        }
    }
    let withheld: HashSet<&str> = opts.disallowed_tools.iter().map(String::as_str).collect();
    Grants {
        allowed: dedup(allowed).into_iter().filter(|rule| !withheld.contains(rule_tool(rule).as_str())).collect(),
        denied: dedup(denied),
    }
}

pub(crate) fn names_tool(rules: &[String], name: &str) -> bool {
    rules.iter().any(|rule| rule_tool(rule) == name)
}

pub(crate) fn withheld_tools(allowed: &[String], extra: &[String]) -> Vec<String> {
    let mut out: Vec<String> = SHELL_TOOLS.iter().filter(|shell| !names_tool(allowed, shell)).map(|s| s.to_string()).collect();
    out.extend(NEVER_TOOLS.iter().map(|s| s.to_string()));
    let seen: HashSet<String> = out.iter().cloned().collect();
    out.extend(unoffered_tools(allowed).into_iter().filter(|name| !seen.contains(name)));
    out.extend(extra.iter().cloned());
    dedup(out)
}

fn unoffered_tools(allowed: &[String]) -> Vec<String> {
    let mut kept: HashSet<String> = UNGATED_TOOLS.iter().chain(READ_TOOLS.iter()).chain(ALWAYS_WITHHELD.iter()).map(|s| s.to_string()).collect();
    for rule in allowed {
        kept.insert(rule_tool(rule));
    }
    for entry in REGISTRY {
        if kept.contains(entry.name) {
            if let Some(underlying) = entry.underlying {
                kept.insert(underlying.to_string());
            }
        }
    }
    if EDIT_TOOLS.iter().any(|name| kept.contains(*name)) {
        kept.extend(EDIT_TOOLS.iter().map(|s| s.to_string()));
    }
    if SHELL_TOOLS.iter().any(|name| kept.contains(*name)) {
        kept.insert(GET_TASK.to_string());
    }
    let families: HashSet<&str> = REGISTRY.iter().filter(|entry| kept.contains(entry.name)).filter_map(|entry| entry.family).collect();
    REGISTRY
        .iter()
        .filter(|entry| {
            let offered = kept.contains(entry.name)
                || entry.underlying.is_some_and(|underlying| kept.contains(underlying))
                || entry.family.is_some_and(|family| kept.contains(family));
            !offered && !families.contains(entry.name) && !entry.hidden
        })
        .map(|entry| entry.name.to_string())
        .collect()
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Disallowed {
    pub(crate) tools: Vec<String>,
    pub(crate) rejected: Vec<String>,
}

pub(crate) fn parse_disallowed(entries: &[String]) -> Disallowed {
    let known: HashSet<&str> = REGISTRY
        .iter()
        .filter(|entry| !entry.hidden)
        .map(|entry| entry.name)
        .chain(UNGATED_TOOLS)
        .chain(SHELL_TOOLS)
        .chain(NEVER_TOOLS)
        .collect();
    let (mut tools, mut rejected) = (Vec::new(), Vec::new());
    for rule in split_rules(entries) {
        let parsed = parse_rule(&rule);
        if parsed.content.is_none() && known.contains(parsed.tool.as_str()) {
            tools.push(parsed.tool);
        } else {
            rejected.push(rule);
        }
    }
    Disallowed { tools: dedup(tools), rejected: dedup(rejected) }
}

pub(crate) fn disallow_refusal(rejected: &[String]) -> String {
    let names: Vec<String> = rejected.iter().map(|name| quote_name(name)).collect();
    let why = if rejected.len() == 1 { "it is not a built-in tool" } else { "they are not built-in tools" };
    format!(
        "{} cannot be disallowed: {why} that this version of Claude Code can remove. Use bare names such as Agent or TaskStop; patterns such as Bash(rm:*) and MCP tools are not accepted.",
        names.join(", ")
    )
}

pub(crate) fn scope_edit_grants(rules: &[String], roots: &[PathBuf]) -> Vec<String> {
    let mut bare: Vec<String> = Vec::new();
    let mut kept = Vec::new();
    for rule in rules {
        let parsed = parse_rule(rule);
        if parsed.content.is_none() && EDIT_TOOLS.contains(&parsed.tool.as_str()) {
            if !bare.contains(&parsed.tool) {
                bare.push(parsed.tool);
            }
            continue;
        }
        kept.push(rule.clone());
    }
    if bare.is_empty() {
        return kept;
    }
    let tools = dedup(std::iter::once("Edit".to_string()).chain(bare));
    for root in roots {
        for name in &tools {
            kept.push(format!("{name}({}/**)", rule_path(root)));
        }
    }
    dedup(kept)
}

pub(crate) fn relative_rule_content(content: &str) -> bool {
    !content.starts_with('/')
        && !content.starts_with('~')
        && !content.starts_with('\\')
        && !content.contains('|')
        && !(content.len() >= 2 && content.as_bytes()[0].is_ascii_alphabetic() && content.as_bytes()[1] == b':')
        && !content.split(['\\', '/']).any(|part| part == "..")
}

pub(crate) fn anchor_relative_rules(rules: &[String], cwd: &Path) -> Vec<String> {
    rules
        .iter()
        .map(|rule| {
            let parsed = parse_rule(rule);
            let file_tool = READ_TOOLS.contains(&parsed.tool.as_str()) || EDIT_TOOLS.contains(&parsed.tool.as_str());
            match parsed.content.as_deref() {
                Some(content) if file_tool && relative_rule_content(content) => {
                    let trimmed = content.strip_prefix("./").map_or(content, |rest| rest.trim_start_matches('/'));
                    let flat = !trimmed.trim_end_matches('/').contains('/');
                    let escaped = trimmed.replace('\\', "\\\\").replace('(', "\\(").replace(')', "\\)");
                    format!("{}({}/{}{escaped})", parsed.tool, rule_path(cwd), if flat { "**/" } else { "" })
                }
                _ => rule.clone(),
            }
        })
        .collect()
}

pub(crate) fn scope_read_grants(rules: &[String], roots: &[PathBuf], files: &[PathBuf]) -> Vec<String> {
    let mut bare = false;
    let mut kept = Vec::new();
    for rule in rules {
        let parsed = parse_rule(rule);
        if parsed.content.is_none() && READ_TOOLS.contains(&parsed.tool.as_str()) {
            bare = true;
            continue;
        }
        kept.push(rule.clone());
    }
    if !bare {
        return kept;
    }
    for root in roots {
        for name in ["Read", "Glob", "Grep"] {
            kept.push(format!("{name}({}/**)", rule_path(root)));
        }
    }
    for file in files {
        kept.push(format!("Read({})", rule_path(file)));
    }
    dedup(kept)
}

pub(crate) fn rule_path(path: &Path) -> String {
    let text = path.to_string_lossy();
    let text = if platform() == "windows" { text.replace('\\', "/") } else { text.into_owned() };
    let bytes = text.as_bytes();
    if bytes.len() >= 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' && bytes[2] == b'/' {
        return format!("//{}/{}", (bytes[0] as char).to_ascii_lowercase(), &text[3..]);
    }
    if text.starts_with('/') { format!("/{text}") } else { format!("//{text}") }
}

pub(crate) fn settings_path(path: &Path) -> String {
    if platform() == "windows" { path.to_string_lossy().into_owned() } else { rule_path(path) }
}

fn probe_failed(label: &str, error: &io::Error) -> Refusal {
    Refusal::new(
        format!(
            "{label}: a plugin, case or version-control path could not be examined ({}) \u{2014} make it readable or remove it",
            errno_code(error).unwrap_or_else(|| "unexpected error".into())
        ),
        "eval fence probe failed",
    )
}

fn code_of(error: &io::Error) -> Option<String> {
    errno_code(error)
}

fn missing_or_notdir(error: &io::Error) -> bool {
    matches!(code_of(error).as_deref(), Some("ENOENT") | Some("ENOTDIR"))
}

fn realpath(path: &Path) -> io::Result<PathBuf> {
    crate::platform::canonicalize(path)
}

fn dirname(path: &Path) -> PathBuf {
    path.parent().map(Path::to_path_buf).unwrap_or_else(|| path.to_path_buf())
}

fn basename(path: &Path) -> String {
    path.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default()
}

fn is_root(path: &Path) -> bool {
    path.parent().is_none()
}

fn normalize(path: &Path) -> PathBuf {
    resolve_lexically(Path::new("/"), &path.to_string_lossy())
}

fn relative(from: &Path, to: &Path) -> PathBuf {
    let from: Vec<Component> = from.components().collect();
    let to: Vec<Component> = to.components().collect();
    let common = from.iter().zip(to.iter()).take_while(|(a, b)| a == b).count();
    let mut out = PathBuf::new();
    for _ in common..from.len() {
        out.push("..");
    }
    for part in &to[common..] {
        out.push(part.as_os_str());
    }
    out
}

fn fold_key(path: &Path) -> String {
    super::credentials::fold_path(&path.to_string_lossy())
}

fn inside_folded(base: &Path, path: &Path) -> bool {
    let (base, path) = (fold_key(base), fold_key(path));
    strictly_inside(Path::new(&base), Path::new(&path))
}

fn same_folded(a: &Path, b: &Path) -> bool {
    fold_key(a) == fold_key(b)
}

fn is_fs_root(path: &Path) -> bool {
    is_root(path)
}

fn parent_unless_root(path: &Path) -> PathBuf {
    let parent = dirname(path);
    if is_fs_root(&parent) { path.to_path_buf() } else { parent }
}

pub(crate) fn has_glob_char(path: &Path) -> bool {
    path.to_string_lossy().contains(['*', '?', '[', ']'])
}

pub(crate) fn with_real_paths(paths: &[PathBuf]) -> Vec<PathBuf> {
    let real: Vec<PathBuf> = paths.iter().map(|path| realpath(path).unwrap_or_else(|_| path.clone())).collect();
    dedup_paths(paths.iter().cloned().chain(real))
}

pub(crate) fn require_rule_safe(path: &Path, label: &str) -> Result<(), Refusal> {
    let text = path.to_string_lossy();
    for part in text.split(['\\', '/']) {
        if part != part.trim() {
            return Err(Refusal::new(
                format!(
                    "{label} directory name \"{}\" starts or ends with whitespace, which cannot be scoped safely in a permission rule \u{2014} rename it",
                    quote_name(part)
                ),
                "eval path segment has edge whitespace",
            ));
        }
    }
    let spelled = if platform() == "windows" { text.replace('\\', "/") } else { text.into_owned() };
    if spelled.starts_with("//") {
        return Err(Refusal::new(
            format!("{label} is on a network (UNC) path, which cannot be scoped \u{2014} run the evaluation from a local checkout"),
            "eval path is UNC",
        ));
    }
    let unsafe_char = |s: &str| s.contains(['(', ')', '[', ']', '{', '}', '*', '?', '!', '#', '\\']);
    if unsafe_char(&spelled) {
        let part = spelled.split('/').find(|part| unsafe_char(part)).unwrap_or("");
        return Err(Refusal::new(
            format!(
                "{label} directory name \"{}\" contains a character that cannot be scoped safely in a permission rule (one of ( ) [ ] {{ }} * ? ! # or a backslash) \u{2014} rename it",
                quote_name(part)
            ),
            "eval path unsafe for permission rule",
        ));
    }
    Ok(())
}

fn rule_safe(path: &Path) -> bool {
    require_rule_safe(path, "probe").is_ok()
}

pub(crate) fn shared_tmp_dirs() -> Vec<PathBuf> {
    let base = ["/tmp", "/var/tmp", "/dev/shm", "/run/shm"];
    match platform() {
        "windows" => Vec::new(),
        "macos" => base.iter().chain(["/private/tmp", "/private/var/tmp"].iter()).map(PathBuf::from).collect(),
        _ => base.iter().map(PathBuf::from).collect(),
    }
}

pub(crate) fn xdg_config_home() -> PathBuf {
    match crate::runtime_env::var("XDG_CONFIG_HOME").ok().map(|value| value.trim().to_string()) {
        Some(value) if !value.is_empty() && crate::platform::is_absolute(&value) => PathBuf::from(value),
        _ => home_dir().join(".config"),
    }
}

fn home_dir() -> PathBuf {
    crate::platform::home_dir().unwrap_or_else(|| PathBuf::from("/"))
}

const WINDOWS_FS: [&str; 13] = ["drvfs", "9p", "virtiofs", "cifs", "smb3", "smbfs", "nfs", "nfs4", "ntfs", "ntfs3", "fuseblk", "vfat", "exfat"];

fn windows_mounts(table: &str) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for line in table.split('\n') {
        let fields: Vec<&str> = line.split(' ').collect();
        let (source, point, kind, options) = (fields.first().copied(), fields.get(1).copied(), fields.get(2).copied(), fields.get(3).copied());
        let (Some(point), Some(kind)) = (point, kind) else { continue };
        if !point.starts_with('/') {
            continue;
        }
        let base_kind = kind.split('.').next().unwrap_or(kind);
        let source = source.unwrap_or("");
        let drive = source.len() >= 2 && source.as_bytes()[0].is_ascii_alphabetic() && source.as_bytes()[1] == b':';
        let unc = source.starts_with("\\\\") || source.starts_with("//");
        let url = source.find(":/").is_some_and(|at| at > 0 && !source[..at].contains(['/', ' ', '\t']));
        let drvfs = options.unwrap_or("").split(',').any(|option| option == "aname=drvfs");
        if WINDOWS_FS.contains(&kind) || WINDOWS_FS.contains(&base_kind) || base_kind == "fuse" || drive || unc || url || drvfs {
            out.push(PathBuf::from(unescape_octal(point)));
        }
    }
    dedup_paths(out)
}

fn unescape_octal(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        if bytes[at] == b'\\' && at + 3 < bytes.len() && bytes[at + 1..at + 4].iter().all(|b| (b'0'..=b'7').contains(b)) {
            let value = (bytes[at + 1] - b'0') as u32 * 64 + (bytes[at + 2] - b'0') as u32 * 8 + (bytes[at + 3] - b'0') as u32;
            if let Some(ch) = char::from_u32(value) {
                let mut buf = [0u8; 4];
                out.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
            }
            at += 4;
        } else {
            out.push(bytes[at]);
            at += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn wsl_windows_mounts(table: Option<&str>) -> Result<Vec<PathBuf>, Refusal> {
    let refuse = |why: &str| {
        Refusal::new(
            format!("A shell tool was granted, but {why}, so the Windows side could not be put out of the sandboxed shell's reach \u{2014} the run was refused."),
            "eval: WSL Windows-side mounts undetermined",
        )
    };
    let owned;
    let table = match table {
        Some(table) => table,
        None => {
            owned = fs::read_to_string("/proc/mounts").map_err(|_| refuse("the WSL mount table (/proc/mounts) cannot be read"))?;
            &owned
        }
    };
    let mounts = windows_mounts(table);
    if mounts.is_empty() {
        return Err(refuse("no Windows filesystem mount was recognized in the WSL mount table"));
    }
    Ok(mounts)
}

fn real_through_missing(path: &Path) -> PathBuf {
    let mut dir = dirname(path);
    let mut tail = vec![basename(path)];
    loop {
        match realpath(&dir) {
            Ok(real) => {
                let mut out = real;
                for part in &tail {
                    out.push(part);
                }
                return out;
            }
            Err(error) => {
                if !missing_or_notdir(&error) || is_root(&dir) {
                    return path.to_path_buf();
                }
                tail.insert(0, basename(&dir));
                dir = dirname(&dir);
            }
        }
    }
}

fn real_dir_spelling(path: &Path) -> PathBuf {
    let real = real_through_missing(path);
    if fs::symlink_metadata(&real).is_ok_and(|meta| meta.file_type().is_symlink()) {
        if let Ok(target) = realpath(&real) {
            if fs::metadata(&target).is_ok_and(|meta| meta.is_dir()) {
                return target;
            }
        }
    }
    real
}

fn real_settings_paths(entries: Vec<String>) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for entry in entries {
        let spelled = match entry.strip_prefix('/') {
            Some(rest) if entry.starts_with("//") => rule_path(&real_dir_spelling(Path::new(rest))),
            _ => entry,
        };
        if seen.insert(spelled.clone()) {
            out.push(spelled);
        }
    }
    out
}

pub(crate) const VCS_DIRS: [&str; 8] = [".git", ".hg", ".svn", ".jj", ".sl", ".bzr", "_darcs", "CVS"];
const RESULT_FILES: [&str; 2] = ["aggregate-result.json", "report.html"];
pub(crate) const GIT_PROTECTED: [&str; 4] = ["hooks", "config", "commondir", "glab-cli"];
pub(crate) const GIT_MARKERS: [&str; 5] = [".git", "HEAD", "objects", "refs", "commondir"];
const SCAN_BUDGET: usize = 20000;
const MANIFEST_SCAN_DEPTH: usize = 3;
const VCS_STORE_BUDGET: usize = 4096;

fn is_result_file(name: &str) -> bool {
    RESULT_FILES.contains(&name.to_lowercase().as_str())
}

fn read_metadata(path: &Path, limit: u64) -> Result<Option<String>, Refusal> {
    let name = basename(path);
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(error) if missing_or_notdir(&error) => return Ok(None),
        Err(_) => {
            return Err(Refusal::new(
                format!("git metadata file \"{name}\" is not a plain readable file"),
                "eval metadata file unreadable or not plain",
            ))
        }
    };
    if meta.file_type().is_symlink() {
        return Err(Refusal::new(
            format!("git metadata file \"{name}\" is not a plain readable file"),
            "eval metadata file unreadable or not plain",
        ));
    }
    if !meta.is_file() {
        return Err(Refusal::new(format!("git metadata file \"{name}\" is not a regular file"), "eval metadata file is not a regular file"));
    }
    if meta.len() > limit {
        return Err(Refusal::new(format!("git metadata file \"{name}\" is larger than {limit} bytes"), "eval metadata file too large"));
    }
    fs::read(path).map(|bytes| Some(String::from_utf8_lossy(&bytes).into_owned())).map_err(|_| {
        Refusal::new(format!("git metadata file \"{name}\" is not a plain readable file"), "eval metadata file unreadable or not plain")
    })
}

fn holds_results(dir: &Path) -> bool {
    let Ok(entries) = fs::read_dir(dir) else { return false };
    let entries: Vec<fs::DirEntry> = entries.flatten().collect();
    if entries.iter().any(|entry| is_result_file(&entry.file_name().to_string_lossy())) {
        return true;
    }
    let mut dirs = 0;
    for entry in &entries {
        if kind_of(entry, "other") != "dir" {
            continue;
        }
        dirs += 1;
        if dirs > 200 {
            continue;
        }
        for name in RESULT_FILES {
            if fs::metadata(entry.path().join(name)).is_ok() {
                return true;
            }
        }
    }
    false
}

fn kind_of(entry: &fs::DirEntry, fallback: &'static str) -> &'static str {
    match entry.file_type() {
        Ok(kind) if kind.is_dir() => "dir",
        Ok(kind) if kind.is_symlink() => "symlink",
        Ok(kind) if kind.is_file() => "file",
        Ok(_) => "other",
        Err(_) => match fs::metadata(entry.path()) {
            Ok(meta) if meta.is_dir() => "dir",
            Ok(meta) if meta.is_file() => "file",
            Ok(_) => "other",
            Err(_) => fallback,
        },
    }
}

pub(crate) fn vcs_dirs(tree: &Path, label: &str, fenced: &[PathBuf], spared: &mut dyn FnMut(PathBuf)) -> Result<Vec<PathBuf>, Refusal> {
    let unresolvable = |error: &io::Error| -> Result<Option<PathBuf>, Refusal> {
        if missing_or_notdir(error) {
            return Ok(None);
        }
        Err(Refusal::new(
            format!(
                "{label}: a version-control directory or one of its pointers could not be resolved ({}) \u{2014} make it readable or remove it",
                code_of(error).unwrap_or_else(|| "unexpected error".into())
            ),
            "eval vcs metadata unresolvable",
        ))
    };
    let resolve = |path: &Path| -> Result<Option<PathBuf>, Refusal> {
        vet_repo_path(&dirname(path), &basename(path), label, &[])?;
        match realpath(path) {
            Ok(real) => Ok(Some(real)),
            Err(error) => unresolvable(&error),
        }
    };
    let resolve_from = |base: &Path, rel: &str| -> Result<Option<PathBuf>, Refusal> {
        vet_repo_path(base, rel, label, &[])?;
        match realpath(&resolve_lexically(base, rel)) {
            Ok(real) => Ok(Some(real)),
            Err(error) => unresolvable(&error),
        }
    };
    let top = resolve(tree)?.unwrap_or_else(|| tree.to_path_buf());
    let mut found: Vec<PathBuf> = vec![top.join(".git")];

    struct Walk<'a> {
        label: &'a str,
        top: PathBuf,
        fenced: &'a [PathBuf],
        found: Vec<PathBuf>,
    }
    impl Walk<'_> {
        fn tree(&mut self, dir: PathBuf, spared: &mut dyn FnMut(PathBuf)) {
            let outside = std::iter::once(&self.top)
                .chain(self.fenced.iter())
                .all(|fence| dir != *fence && !strictly_inside(fence, &dir) && !strictly_inside(&dir, fence));
            if outside {
                self.found.push(dir);
            } else if dir != self.top && !strictly_inside(&dir, &self.top) {
                spared(dir);
            }
        }
    }
    let mut walk = Walk { label, top: top.clone(), fenced, found: Vec::new() };
    walk.found.append(&mut found);

    fn stores(walk: &mut Walk, dir: &Path, kind: &str, only: Option<&[&str]>, resolve: &dyn Fn(&Path) -> Result<Option<PathBuf>, Refusal>) -> Result<(), Refusal> {
        let defaults: &[&str] = match kind {
            ".git" => &["objects", "objects/pack", "lfs"],
            ".hg" | ".sl" => &["store"],
            ".svn" => &["pristine"],
            ".jj" => &["repo", "repo/store"],
            ".bzr" => &["repository"],
            "_darcs" => &["patches", "pristine.hashed", "inventories"],
            _ => &[],
        };
        for sub in only.unwrap_or(defaults) {
            let Some(store) = resolve(&dir.join(sub))? else { continue };
            if store != dir && !strictly_inside(dir, &store) {
                walk.found.push(store);
                continue;
            }
            let entries = match fs::read_dir(&store) {
                Ok(entries) => entries.flatten().collect::<Vec<_>>(),
                Err(error) if missing_or_notdir(&error) => Vec::new(),
                Err(error) => return Err(probe_failed(walk.label, &error)),
            };
            for (count, entry) in entries.iter().enumerate() {
                if count + 1 > VCS_STORE_BUDGET {
                    return Err(Refusal::new(
                        format!("{}: a version-control store holds too many top-level entries to examine \u{2014} refusing to run", walk.label),
                        "eval fence: vcs store too large to screen",
                    ));
                }
                if kind_of(entry, "unknown") != "symlink" {
                    continue;
                }
                if let Some(target) = resolve(&store.join(entry.file_name()))? {
                    if !strictly_inside(dir, &target) {
                        walk.found.push(target);
                    }
                }
            }
        }
        Ok(())
    }

    fn git_dir(
        walk: &mut Walk,
        dir: &Path,
        depth: usize,
        resolve: &dyn Fn(&Path) -> Result<Option<PathBuf>, Refusal>,
        resolve_from: &dyn Fn(&Path, &str) -> Result<Option<PathBuf>, Refusal>,
        spared: &mut dyn FnMut(PathBuf),
    ) -> Result<(), Refusal> {
        stores(walk, dir, ".git", None, resolve)?;
        let objects = dir.join("objects");
        let alternates = read_metadata(&objects.join("info").join("alternates"), 4096)?.unwrap_or_default();
        for line in alternates.split('\n') {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let Some(store) = resolve_from(&objects, line)? else { continue };
            walk.found.push(store.clone());
            if basename(&store) == "objects" {
                let parent = dirname(&store);
                walk.found.push(parent.clone());
                if basename(&parent) == ".git" {
                    walk.tree(dirname(&parent), spared);
                }
                if depth < 5 {
                    git_dir(walk, &parent, depth + 1, resolve, resolve_from, spared)?;
                }
            }
        }
        let worktrees = match fs::read_dir(dir.join("worktrees")) {
            Ok(entries) => entries.flatten().collect::<Vec<_>>(),
            Err(error) if missing_or_notdir(&error) => Vec::new(),
            Err(error) => return Err(probe_failed(walk.label, &error)),
        };
        if worktrees.len() > 200 {
            return Err(Refusal::new(
                format!("{}: a git directory of the plugin registers more linked worktrees than can be screened", walk.label),
                "eval plugin git dir has too many worktrees",
            ));
        }
        for entry in worktrees {
            let admin = dir.join("worktrees").join(entry.file_name());
            let pointer = read_metadata(&admin.join("gitdir"), 4096)?.unwrap_or_default();
            let pointer = pointer.trim();
            if !pointer.is_empty() {
                if let Some(target) = resolve_from(&admin, pointer)? {
                    walk.tree(dirname(&target), spared);
                }
            }
        }
        Ok(())
    }

    let head_exists = |dir: &Path, label: &str| -> Result<bool, Refusal> {
        match fs::metadata(dir.join("HEAD")) {
            Ok(_) => Ok(true),
            Err(error) if is_missing_error(&error) => Ok(false),
            Err(error) => Err(probe_failed(label, &error)),
        }
    };

    let mut dir = top.clone();
    loop {
        let mut repo = false;
        for kind in VCS_DIRS {
            let Some(vcs) = resolve(&dir.join(kind))? else { continue };
            walk.found.push(vcs.clone());
            stores(&mut walk, &vcs, kind, None, &resolve)?;
            if kind != ".git" {
                let (pointer_file, up): (PathBuf, fn(&Path) -> PathBuf) = match kind {
                    ".hg" | ".sl" => (vcs.join("sharedpath"), |p: &Path| dirname(p)),
                    ".jj" => (vcs.join("repo"), |p: &Path| dirname(&dirname(p))),
                    _ => continue,
                };
                let is_file = match fs::metadata(&pointer_file) {
                    Ok(meta) => meta.is_file(),
                    Err(error) if missing_or_notdir(&error) => false,
                    Err(error) => return Err(probe_failed(label, &error)),
                };
                if !is_file {
                    continue;
                }
                let pointer = read_metadata(&pointer_file, 4096)?.unwrap_or_default();
                let pointer = pointer.trim();
                if pointer.is_empty() {
                    continue;
                }
                let Some(shared) = resolve_from(&vcs, pointer)? else { continue };
                walk.found.push(shared.clone());
                walk.tree(up(&shared), spared);
                let only: Option<&[&str]> = if kind == ".jj" { Some(&["store"]) } else { None };
                stores(&mut walk, &shared, kind, only, &resolve)?;
                continue;
            }
            let meta = match fs::metadata(&vcs) {
                Ok(meta) => meta,
                Err(error) if is_missing_error(&error) => continue,
                Err(error) => return Err(probe_failed(label, &error)),
            };
            if meta.is_file() {
                let text = read_metadata(&vcs, 4096)?.unwrap_or_default();
                let pointer = text.lines().find_map(|line| line.strip_prefix("gitdir:")).map(str::trim).filter(|p| !p.is_empty());
                let Some(pointer) = pointer else { continue };
                let Some(git) = resolve_from(&dirname(&vcs), pointer)? else { continue };
                walk.found.push(git.clone());
                git_dir(&mut walk, &git, 0, &resolve, &resolve_from, spared)?;
                let common = read_metadata(&git.join("commondir"), 4096)?.unwrap_or_default();
                let common = common.trim();
                if !common.is_empty() {
                    if let Some(shared) = resolve_from(&git, common)? {
                        walk.found.push(shared.clone());
                        git_dir(&mut walk, &shared, 0, &resolve, &resolve_from, spared)?;
                        walk.tree(dirname(&shared), spared);
                    }
                }
                repo = head_exists(&git, label)? || repo;
            } else {
                git_dir(&mut walk, &vcs, 0, &resolve, &resolve_from, spared)?;
                repo = head_exists(&vcs, label)? || repo;
            }
        }
        if repo && dir != top {
            break;
        }
        let parent = dirname(&dir);
        if parent == dir {
            break;
        }
        dir = parent;
    }
    Ok(dedup_paths(walk.found))
}

fn is_missing_error(error: &io::Error) -> bool {
    code_of(error).as_deref() == Some("ENOENT")
}

pub(crate) fn resolve_inside(root: &Path, rel: &str, label: &str, root_label: &str) -> Result<PathBuf, Refusal> {
    vet_repo_path(root, rel, label, &[])?;
    let lexical = resolve_lexically(root, rel);
    let real_root = realpath(root).unwrap_or_else(|_| resolve_lexically(&super::cwd(), &root.to_string_lossy()));
    let inside = resolve_lexically(&real_root, rel);
    if inside != real_root && !strictly_inside(&real_root, &inside) {
        return Err(Refusal::new(
            format!("{label}: path \"{rel}\" escapes the {root_label} (`..` or an absolute path) \u{2014} it must name something inside it"),
            "case-authored path escapes its root",
        ));
    }
    realpath(&lexical).map_err(|error| {
        let code = code_of(&error);
        match code.as_deref() {
            Some("ENOENT") | Some("ENOTDIR") => {
                Refusal::new(format!("{label}: path \"{rel}\" does not exist"), "case-authored path does not exist").with_code(code)
            }
            _ => Refusal::new(
                format!("{label}: path \"{rel}\" is unreadable ({})", code.clone().unwrap_or_else(|| "unknown error".into())),
                "case-authored path unreadable",
            )
            .with_code(code),
        }
    })
}

pub(crate) fn case_path(case: &Case, rel: &str) -> Result<PathBuf, Refusal> {
    resolve_inside(&case.case_dir, rel, &format!("case \"{}\"", case.name), "case directory")
}

fn case_roots(case: &Case) -> Vec<PathBuf> {
    std::iter::once(&case.case_dir)
        .chain(case.plugin_dirs_under_test.iter())
        .map(|dir| realpath(dir).unwrap_or_else(|_| dir.clone()))
        .collect()
}

pub(crate) fn case_file(case: &Case, rel: &str, what: &str) -> Result<PathBuf, Refusal> {
    let path = case_path(case, rel)?;
    let roots = case_roots(case);
    let meta = crate::platform::stat(&path).ok();
    let plain = meta.as_ref().is_some_and(|meta| meta.is_file() && nlink(meta) <= 1);
    if !roots.iter().any(|root| strictly_inside(root, &path)) || !plain {
        return Err(Refusal::new(
            format!(
                "case \"{}\": {what} \"{rel}\" resolves (through a link) outside the case directory and the plugin under test, or is not a plain single-link file",
                case.name
            ),
            "eval case file escapes suite via link",
        ));
    }
    Ok(path)
}

fn nlink(meta: &crate::platform::Stat) -> u64 {
    use crate::platform::MetadataExt;
    meta.nlink()
}

pub(crate) fn add_dirs(case: &Case) -> Result<Vec<PathBuf>, Refusal> {
    let resolved = case.context.add_dirs.iter().map(|dir| case_path(case, dir)).collect::<Result<Vec<_>, _>>()?;
    let roots = case_roots(case);
    for (index, dir) in resolved.iter().enumerate() {
        if !roots.iter().any(|root| root == dir || strictly_inside(root, dir)) {
            return Err(Refusal::new(
                format!(
                    "case \"{}\": add_dirs entry \"{}\" resolves (through a link) outside the case directory and the plugin under test \u{2014} it may only grant reads inside them",
                    case.name, case.context.add_dirs[index]
                ),
                "add_dirs resolves outside case/plugin",
            ));
        }
    }
    Ok(resolved)
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct ReadScope {
    pub(crate) read_roots: Vec<PathBuf>,
    pub(crate) read_files: Vec<PathBuf>,
    pub(crate) denies: Vec<String>,
    pub(crate) deny_paths: Vec<PathBuf>,
}

pub(crate) fn read_scope(case: &Case, add_dirs: &[PathBuf]) -> Result<ReadScope, Refusal> {
    let label = format!("case \"{}\"", quote_name(&case.name));
    let label = label.as_str();
    let segments: Vec<String> = if case.eval_dir_segments.is_empty() {
        vec![super::target::DEFAULT_EVAL_DIR.to_string()]
    } else {
        case.eval_dir_segments.clone()
    };
    let within = |a: &Path, b: &Path| strictly_inside(a, b);
    let same_or_within = |a: &Path, b: &Path| a == b || strictly_inside(a, b);
    let real = |path: &Path| -> Result<PathBuf, Refusal> {
        vet_repo_path(&dirname(path), &basename(path), label, &[])?;
        match realpath(path) {
            Ok(real) => Ok(real),
            Err(error) if code_of(&error).as_deref() == Some("ENOENT") => Ok(path.to_path_buf()),
            Err(error) => Err(Refusal::new(
                format!(
                    "{label}: a plugin, case or add_dirs path could not be resolved ({}) \u{2014} make it readable or remove it",
                    code_of(&error).unwrap_or_else(|| "unexpected error".into())
                ),
                "eval path unresolvable",
            )),
        }
    };
    let links = |path: &Path| -> Result<u64, Refusal> { crate::platform::stat(path).map(|meta| nlink(&meta)).map_err(|error| probe_failed(label, &error)) };
    let key = |text: &str| super::credentials::fold_path(text);
    let ends_with = |path: &Path, tail: &[String]| -> bool {
        let parts: Vec<String> = path.to_string_lossy().split('/').map(str::to_string).collect();
        parts.len() >= tail.len() && tail.iter().enumerate().all(|(at, part)| key(&parts[parts.len() - tail.len() + at]) == key(part))
    };
    let mut eval_segments: Vec<Vec<String>> = vec![segments.clone(), vec![super::target::DEFAULT_EVAL_DIR.to_string()]];
    for plugin in &case.plugin_dirs_under_test {
        if let Ok(resolved) = super::target::resolve_eval_dir(&super::target::EvalDirRequest::new(None, Some(plugin.clone()))) {
            eval_segments.push(resolved.value.segments);
        }
        eval_segments.extend(super::target::manifest_eval_dirs(plugin)?);
    }
    let same_name = |a: &str, b: &str| key(a) == key(b);
    let is_vcs = |name: &str| VCS_DIRS.iter().any(|vcs| same_name(name, vcs));
    let list = |dir: &Path, absent_ok: bool| -> Result<Option<Vec<fs::DirEntry>>, Refusal> {
        let entries = match fs::read_dir(dir) {
            Ok(entries) => entries,
            Err(error) => {
                if absent_ok && code_of(&error).as_deref() == Some("ENOENT") {
                    return Ok(Some(Vec::new()));
                }
                return Ok(None);
            }
        };
        let entries: Vec<fs::DirEntry> = entries.flatten().collect();
        for entry in &entries {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name.contains('\u{FFFD}') {
                return Err(Refusal::new(
                    format!(
                        "{label}: \"{}\" under a plugin or eval directory is not a valid UTF-8 name (or imitates one that is not) \u{2014} rename or remove it",
                        quote_name(&name)
                    ),
                    "eval tree has undecodable name",
                ));
            }
        }
        Ok(Some(entries))
    };
    let unlistable = |dir: &Path, top: &Path| -> Refusal {
        let rel = relative(top, dir);
        let rel = if rel.as_os_str().is_empty() { ".".to_string() } else { rel.to_string_lossy().into_owned() };
        Refusal::new(
            format!("{label}: cannot list \"{}\" under a plugin or eval directory \u{2014} make it readable or remove it", quote_name(&rel)),
            "eval directory unlistable",
        )
    };

    let case_real = real(&case.case_dir)?;
    let plugins_real = case.plugin_dirs_under_test.iter().map(|dir| real(dir)).collect::<Result<Vec<_>, _>>()?;
    let plugins_lexical = &case.plugin_dirs_under_test;
    let eval_segments_ref = std::cell::RefCell::new(eval_segments);
    let is_eval_dir = |path: &Path| eval_segments_ref.borrow().iter().any(|tail| ends_with(path, tail));
    let outermost_eval = |path: &Path, roots: &[PathBuf]| -> Option<PathBuf> {
        let mut found = None;
        let mut dir = dirname(path);
        while roots.iter().any(|root| same_or_within(root, &dir)) {
            if is_eval_dir(&dir) {
                found = Some(dir.clone());
            }
            if is_root(&dir) {
                break;
            }
            dir = dirname(&dir);
        }
        found
    };
    let from_real = outermost_eval(&case_real, &plugins_real);
    let from_lexical = match outermost_eval(&case.case_dir, plugins_lexical) {
        Some(dir) => Some(real(&dir)?),
        None => None,
    };
    let candidates: Vec<PathBuf> =
        dedup_paths([from_real, from_lexical].into_iter().flatten()).into_iter().filter(|dir| same_or_within(dir, &case_real)).collect();
    let case_parent = dirname(&case_real);
    let nearest_eval = || -> Option<PathBuf> {
        let mut dir = dirname(&case_real);
        while dir != dirname(&dir) {
            if is_eval_dir(&dir) {
                return Some(dir);
            }
            dir = dirname(&dir);
        }
        None
    };
    let eval_root = candidates
        .iter()
        .find(|dir| candidates.iter().all(|other| same_or_within(dir, other)))
        .cloned()
        .or_else(|| candidates.first().cloned())
        .or_else(nearest_eval)
        .unwrap_or_else(|| if plugins_real.iter().any(|plugin| same_or_within(plugin, &case_parent)) { case_parent.clone() } else { case_real.clone() });
    let add_real = add_dirs.iter().map(|dir| real(dir)).collect::<Result<Vec<_>, _>>()?;
    for dir in &add_real {
        match fs::metadata(dir) {
            Ok(meta) if !meta.is_dir() => {
                return Err(Refusal::new(format!("{label}: an add_dir must name a directory, not a file"), "eval add_dir is not a directory"))
            }
            Ok(_) => {}
            Err(error) if code_of(&error).as_deref() == Some("ENOENT") => {}
            Err(error) => return Err(probe_failed(label, &error)),
        }
    }
    let case_names: Vec<String> = match fs::read_dir(&case_real) {
        Ok(entries) => entries.flatten().map(|entry| entry.file_name().to_string_lossy().into_owned()).collect(),
        Err(error) if code_of(&error).as_deref() == Some("ENOENT") => Vec::new(),
        Err(error) => return Err(probe_failed(label, &error)),
    };
    let reserved = |name: &str| -> Result<PathBuf, Refusal> {
        let matches: Vec<&String> = case_names.iter().filter(|entry| same_name(entry, name)).collect();
        if matches.len() > 1 {
            return Err(Refusal::new(
                format!("{label}: the case directory has more than one entry named \"{name}\" up to letter case \u{2014} keep exactly one"),
                "eval case has case-variant duplicates of a reserved directory",
            ));
        }
        let path = case_real.join(matches.first().map(|s| s.as_str()).unwrap_or(name));
        let meta = match fs::symlink_metadata(&path) {
            Ok(meta) => Some(meta),
            Err(error) if code_of(&error).as_deref() == Some("ENOENT") => None,
            Err(error) => return Err(probe_failed(label, &error)),
        };
        if meta.as_ref().is_some_and(|meta| meta.file_type().is_symlink()) {
            return Err(Refusal::new(
                format!("{label}: \"{name}\" must be a real directory inside the case, not a symbolic link"),
                "eval case reserved directory is a symlink",
            ));
        }
        if meta.is_none() { Ok(path) } else { real(&path) }
    };
    let graders_dir = reserved("graders")?;
    let mocks_dir = reserved("mocks")?;
    let prefix_of = |base: &Path, path: &Path| path == base || path.starts_with(base);
    let suite_dir = || -> Option<PathBuf> {
        let mut dir = resolve_lexically(&super::cwd(), &case.case_dir.to_string_lossy());
        let folded = matches!(platform(), "macos" | "windows" | "wsl");
        for _ in 0..64 {
            let parts: Vec<String> = dir.to_string_lossy().split('/').map(str::to_string).collect();
            if super::target::segments_suffix(&parts, &segments, folded) {
                return Some(dir);
            }
            let parent = dirname(&dir);
            if parent == dir {
                break;
            }
            dir = parent;
        }
        None
    };
    let mut baselines: Vec<PathBuf> = Vec::new();
    for grader in &case.graders {
        let GraderKind::Baseline { baseline_file, .. } = &grader.kind else { continue };
        let target = resolve_lexically(&case_real, baseline_file);
        let target_text = target.to_string_lossy();
        let network = |text: &str| text.starts_with("//") || text.starts_with("\\\\") || super::is_automounter_path(text);
        let mut roots: Vec<PathBuf> = vec![case.case_dir.clone(), case_real.clone(), eval_root.clone()];
        roots.extend(suite_dir());
        roots.extend(case.plugin_dirs_under_test.iter().cloned());
        if crate::platform::is_absolute(baseline_file)
            || network(baseline_file)
            || network(&target_text)
            || !roots.iter().any(|root| prefix_of(&resolve_lexically(&super::cwd(), &root.to_string_lossy()), &target))
        {
            return Err(Refusal::new(
                format!("{label}: a baseline grader's baseline_file must be a relative path inside the suite or the plugin under test"),
                "eval: baseline_file not relative",
            ));
        }
        baselines.push(real(&target)?);
    }
    for dir in &add_real {
        if same_or_within(dir, &case_real)
            || same_or_within(dir, &eval_root)
            || plugins_real.iter().any(|plugin| dir == plugin)
            || (within(&eval_root, dir) && !within(&case_real, dir))
            || same_or_within(dir, &graders_dir)
            || same_or_within(&graders_dir, dir)
            || same_or_within(dir, &mocks_dir)
            || same_or_within(&mocks_dir, dir)
            || baselines.iter().any(|file| within(dir, file))
        {
            return Err(Refusal::new(
                format!("{label}: an add_dir may only name fixture directories inside this case \u{2014} not the case directory itself, its graders, a sibling case, an eval directory, or the plugin root"),
                "eval add_dir covers case definitions",
            ));
        }
    }
    let fenced_trees: Vec<PathBuf> = plugins_real.iter().cloned().chain([eval_root.clone(), case_real.clone()]).collect();
    let case_plugins: Vec<PathBuf> = plugins_real.iter().filter(|plugin| within(&eval_root, plugin)).cloned().collect();
    for plugin in &case_plugins {
        if !within(&case_real, plugin)
            || [&graders_dir, &mocks_dir].iter().any(|dir| same_or_within(plugin, dir) || same_or_within(dir, plugin))
            || baselines.iter().any(|file| same_or_within(plugin, file))
        {
            return Err(Refusal::new(
                format!("{label}: a plugins entry names the case directory, its graders or mocks, or a directory covering them \u{2014} a plugin shipped with a case must sit in its own subdirectory"),
                "eval case plugin covers case material",
            ));
        }
    }
    let openings: Vec<PathBuf> = add_real.iter().chain(case_plugins.iter()).cloned().collect();
    let in_opening = |path: &Path| openings.iter().any(|dir| same_or_within(dir, path));
    let above_opening = |path: &Path| openings.iter().any(|dir| within(path, dir));

    let mut fence = Fence { label, read_roots: Vec::new(), read_files: Vec::new(), denies: Vec::new(), deny_paths: Vec::new(), seen: HashSet::new(), spellings: Vec::new(), fenced_trees: fenced_trees.clone() };
    for dir in case.plugin_dirs.iter().chain(case.plugin_dirs_under_test.iter()) {
        let lexical = resolve_lexically(&super::cwd(), &dir.to_string_lossy());
        let canonical = real(dir)?;
        if lexical != canonical && !fence.spellings.iter().any(|(_, known)| *known == lexical) {
            fence.spellings.push((canonical, lexical));
        }
    }

    let screen_eval = |fence: &mut Fence, top: &Path| -> Result<(), Refusal> {
        let mut count = 0usize;
        let shipped = case_plugins.iter().any(|plugin| same_or_within(plugin, top));
        let mut stack = vec![top.to_path_buf()];
        while let Some(dir) = stack.pop() {
            let entries = list(&dir, dir == top)?.ok_or_else(|| unlistable(&dir, top))?;
            for entry in entries {
                count += 1;
                if count > SCAN_BUDGET {
                    return Err(Refusal::new(
                        format!("{label}: the eval directory holds more than {SCAN_BUDGET} entries \u{2014} move large fixtures out of it"),
                        "eval suite too large to screen",
                    ));
                }
                let path = dir.join(entry.file_name());
                if !shipped && case_plugins.iter().any(|plugin| same_or_within(plugin, &path)) {
                    continue;
                }
                let kind = kind_of(&entry, "unknown");
                let name = entry.file_name().to_string_lossy().into_owned();
                if kind == "unknown" {
                    return Err(Refusal::new(
                        format!("{label}: cannot tell what \"{}\" under the eval directory is \u{2014} make it readable or remove it", quote_name(&name)),
                        "eval case tree entry unclassifiable",
                    ));
                }
                let opened = if shipped { add_real.iter().any(|dir| same_or_within(dir, &path)) } else { in_opening(&path) };
                if kind == "symlink" && opened {
                    continue;
                }
                if kind == "symlink" {
                    let target = real(&path)?;
                    if target == path {
                        return Err(Refusal::new(
                            format!("{label}: \"{}\" under the eval directory is a symbolic link whose target cannot be resolved \u{2014} remove it or point it at an existing file", quote_name(&name)),
                            "eval suite link unresolvable",
                        ));
                    }
                    if add_real.contains(&target) {
                        continue;
                    }
                    let meta = crate::platform::stat(&target).map_err(|error| probe_failed(label, &error))?;
                    if !meta.is_dir() {
                        fence.file(&path)?;
                        if nlink(&meta) > 1 {
                            return Err(Refusal::new(
                                format!(
                                    "{label}: \"{}\" under the eval directory links to a file with {} names \u{2014} case definitions must not be reachable by another name",
                                    quote_name(&relative(top, &path).to_string_lossy()),
                                    nlink(&meta)
                                ),
                                "eval suite links to hard-linked file",
                            ));
                        }
                        fence.file(&target)?;
                        continue;
                    }
                    return Err(Refusal::new(
                        format!("{label}: \"{}\" under the eval directory is a symbolic link to a directory \u{2014} case definitions must be plain files and directories", quote_name(&name)),
                        "eval case tree contains a symlink",
                    ));
                }
                if kind == "dir" {
                    stack.push(path);
                } else if kind == "file" && links(&path)? > 1 {
                    return Err(if opened {
                        Refusal::new(
                            format!("{label}: \"{}\" inside an add_dir has more than one hard link \u{2014} fixtures must be plain copies", quote_name(&relative(top, &path).to_string_lossy())),
                            "eval add_dir file hard-linked",
                        )
                    } else {
                        Refusal::new(
                            format!("{label}: \"{}\" under the eval directory has more than one hard link \u{2014} case definitions must not be reachable by another name", quote_name(&name)),
                            "eval case file hard-linked",
                        )
                    });
                }
            }
        }
        Ok(())
    };

    for file in &baselines {
        fence.file(file)?;
        let meta = match crate::platform::stat(file) {
            Ok(meta) => Some(meta),
            Err(error) if code_of(&error).as_deref() == Some("ENOENT") => None,
            Err(error) => return Err(probe_failed(label, &error)),
        };
        if meta.as_ref().is_some_and(|meta| !meta.is_file()) {
            return Err(Refusal::new(format!("{label}: a baseline grader's baseline_file must name a regular file"), "eval baseline reference is not a regular file"));
        }
        if meta.as_ref().is_some_and(|meta| nlink(meta) > 1) {
            return Err(Refusal::new(
                format!("{label}: a baseline grader's reference file is hard-linked (has another name) \u{2014} keep a single copy"),
                "eval baseline reference is hard-linked",
            ));
        }
    }

    let mut vcs_paths: HashSet<PathBuf> = HashSet::new();
    let mut spared: Vec<PathBuf> = Vec::new();
    let add_spared = |spared: &mut Vec<PathBuf>, dir: PathBuf| {
        if !spared.contains(&dir) {
            spared.push(dir);
        }
    };
    let mark_vcs = |fence: &mut Fence, vcs_paths: &mut HashSet<PathBuf>, path: &Path| -> Result<(), Refusal> {
        fence.tree(path)?;
        for spelling in fence.spelled(path) {
            vcs_paths.insert(spelling);
        }
        Ok(())
    };
    let eval_joined: Vec<String> = eval_segments_ref.borrow().iter().map(|tail| tail.join("/")).collect();

    for tree in dedup_paths(fenced_trees.iter().cloned()) {
        let mut found_spared = Vec::new();
        for dir in vcs_dirs(&tree, label, &fenced_trees, &mut |dir| found_spared.push(dir))? {
            mark_vcs(&mut fence, &mut vcs_paths, &dir)?;
        }
        for dir in found_spared {
            add_spared(&mut spared, dir);
        }
    }

    let walk_plugin = |fence: &mut Fence, vcs_paths: &mut HashSet<PathBuf>, spared: &mut Vec<PathBuf>, top: &Path, kind: &str| -> Result<(), Refusal> {
        let mut count = 0usize;
        let mut stack = vec![top.to_path_buf()];
        while let Some(dir) = stack.pop() {
            if same_or_within(&eval_root, &dir) && !case_plugins.iter().any(|plugin| same_or_within(plugin, &dir)) {
                continue;
            }
            let entries = list(&dir, dir == top)?.ok_or_else(|| unlistable(&dir, top))?;
            if dir != top || !plugins_real.contains(&top.to_path_buf()) {
                for tail in super::target::manifest_eval_dirs(&dir)? {
                    let nested = tail.iter().fold(dir.clone(), |acc, part| acc.join(part));
                    let target = real(&nested)?;
                    if target != nested && !plugins_real.iter().any(|plugin| same_or_within(plugin, &target)) && kind == "plugin" {
                        return Err(Refusal::new(
                            format!("{label}: {} is an eval-directory link that points outside the plugin \u{2014} remove it", quote_name(&relative(top, &nested).to_string_lossy())),
                            "eval nested suite link escapes plugin",
                        ));
                    }
                    let fence_it = |path: &Path| !same_or_within(&eval_root, path) || case_plugins.iter().any(|plugin| same_or_within(plugin, path));
                    for path in dedup_paths([nested.clone(), target.clone()]) {
                        if fence_it(&path) {
                            fence.tree(&path)?;
                        }
                    }
                    if target != nested && !plugins_real.iter().any(|plugin| same_or_within(plugin, &target)) {
                    } else if fence_it(&target) {
                        match screen_eval(fence, &target) {
                            Err(error) if matches!(error.code.as_deref(), Some("ENOENT") | Some("ENOTDIR")) => {}
                            other => other?,
                        }
                    }
                }
            }
            for entry in entries {
                count += 1;
                if count > SCAN_BUDGET {
                    return Err(Refusal::new(
                        if kind == "plugin" {
                            format!("{label}: a plugin directory holds more than {SCAN_BUDGET} entries to check for eval directories \u{2014} point the case at a smaller plugin directory")
                        } else {
                            format!("{label}: a checkout sharing the plugin's repository holds more than {SCAN_BUDGET} entries to check for eval directories \u{2014} run from a standalone clone")
                        },
                        "eval plugin too large to screen",
                    ));
                }
                let name = entry.file_name().to_string_lossy().into_owned();
                let path = dir.join(&name);
                if is_vcs(&name) {
                    mark_vcs(fence, vcs_paths, &path)?;
                    let mut found_spared = Vec::new();
                    let dirs = vcs_dirs(&dir, label, &fenced_trees, &mut |dir| found_spared.push(dir))?;
                    for dir in found_spared {
                        add_spared(spared, dir);
                    }
                    for vcs in dirs {
                        mark_vcs(fence, vcs_paths, &vcs)?;
                    }
                    continue;
                }
                let kind_here = kind_of(&entry, "unknown");
                if kind_here == "unknown" {
                    fence.tree(&path)?;
                    continue;
                }
                if same_name(&name, "node_modules") {
                    if kind_here != "dir" {
                        fence.tree(&path)?;
                        continue;
                    }
                    let base = fence.rule_text(&path)?;
                    for tail in &eval_joined {
                        fence.denies.push(format!("Read({base}/**/{tail})"));
                        fence.denies.push(format!("Read({base}/**/{tail}/**)"));
                    }
                    for found in bounded_eval_scan(&path, &list, &unlistable, &is_eval_dir)? {
                        fence.tree(&found)?;
                    }
                    continue;
                }
                if kind_here == "file" && is_result_file(&name) {
                    if kind == "plugin" && links(&path)? > 1 {
                        return Err(hard_linked_plugin_file(label));
                    }
                    fence.file(&path)?;
                    continue;
                }
                if kind_here == "symlink" && is_eval_dir(&path) {
                    fence.tree(&path)?;
                    let target = real(&path)?;
                    if kind == "plugin" && !plugins_real.iter().any(|plugin| same_or_within(plugin, &target)) {
                        return Err(Refusal::new(
                            format!("{label}: {} is an eval-directory link that points outside the plugin \u{2014} remove it", quote_name(&relative(top, &path).to_string_lossy())),
                            "eval suite link leaves the plugin",
                        ));
                    }
                    if !plugins_real.iter().any(|plugin| same_or_within(plugin, &target)) {
                        fence.tree(&target)?;
                    } else if !same_or_within(&eval_root, &target) || case_plugins.iter().any(|plugin| same_or_within(plugin, &target)) {
                        fence.tree(&target)?;
                        screen_eval(fence, &target)?;
                    }
                    continue;
                }
                if kind_here != "dir" {
                    if kind_here == "file" && links(&path)? > 1 {
                        if kind == "spared" {
                            fence.file(&path)?;
                            continue;
                        }
                        return Err(hard_linked_plugin_file(label));
                    }
                    continue;
                }
                if same_or_within(&eval_root, &path) && !case_plugins.iter().any(|plugin| same_or_within(plugin, &path)) {
                    continue;
                }
                if is_eval_dir(&path) {
                    fence.tree(&path)?;
                    screen_eval(fence, &path)?;
                } else if holds_results(&path) {
                    fence.tree(&path)?;
                } else {
                    stack.push(path);
                }
            }
        }
        Ok(())
    };

    let scan_manifests = |dirs: &[PathBuf]| -> Result<(), Refusal> {
        for top in dirs {
            let mut count = 0usize;
            let mut stack = vec![(top.clone(), 0usize)];
            while let Some((dir, depth)) = stack.pop() {
                eval_segments_ref.borrow_mut().extend(super::target::manifest_eval_dirs(&dir)?);
                if depth >= MANIFEST_SCAN_DEPTH {
                    continue;
                }
                count += 1;
                if count > SCAN_BUDGET {
                    return Err(Refusal::new(
                        format!("{label}: too many directories to examine for eval manifests \u{2014} refusing to run"),
                        "eval fence: manifest scan budget exceeded",
                    ));
                }
                for child in subdirectories(&dir, label)? {
                    let name = basename(&child);
                    if !is_vcs(&name) && !same_name(&name, "node_modules") {
                        stack.push((child, depth + 1));
                    }
                }
            }
        }
        Ok(())
    };

    let mut scanned: HashSet<PathBuf> = HashSet::new();
    let mut walked: HashSet<PathBuf> = HashSet::new();
    for _ in 0..8 {
        let fresh: Vec<PathBuf> = spared.iter().filter(|dir| !scanned.contains(*dir)).cloned().collect();
        let before = eval_segments_ref.borrow().len();
        scan_manifests(&fresh)?;
        scanned.extend(fresh);
        let grew = eval_segments_ref.borrow().len() > before;
        let trees: Vec<PathBuf> = plugins_real.iter().chain(spared.clone().iter()).cloned().collect();
        for tree in trees {
            if grew || !walked.contains(&tree) {
                let kind = if plugins_real.contains(&tree) { "plugin" } else { "spared" };
                walk_plugin(&mut fence, &mut vcs_paths, &mut spared, &tree, kind)?;
                walked.insert(tree);
            }
        }
        if spared.iter().all(|dir| scanned.contains(dir)) {
            break;
        }
    }
    if !spared.iter().all(|dir| scanned.contains(dir)) {
        return Err(Refusal::new(
            format!("{label}: the repository layout keeps revealing further working trees \u{2014} refusing to run"),
            "eval fence: spared-tree fixed point not reached",
        ));
    }
    for dir in &case.plugin_dirs {
        let plugin = real(dir)?;
        if !case_plugins.contains(&plugin) && fence.deny_paths.iter().any(|denied| same_or_within(denied, &plugin)) {
            return Err(Refusal::new(
                format!("{label}: a plugin listed by the case lies inside an eval suite or another fenced directory \u{2014} move it out of the suite"),
                "eval: case plugin inside a fenced suite",
            ));
        }
    }
    // Reads the child gets beside a case plugin on the way down to the eval
    // root.
    for dir in &case.plugin_dirs {
        let plugin = real(dir)?;
        let lexical = resolve_lexically(&super::cwd(), &dir.to_string_lossy());
        let spell = |path: &Path| -> Vec<PathBuf> {
            if lexical == plugin {
                vec![path.to_path_buf()]
            } else {
                let rest = path.strip_prefix(&plugin).map(Path::to_path_buf).unwrap_or_default();
                vec![path.to_path_buf(), if rest.as_os_str().is_empty() { lexical.clone() } else { lexical.join(rest) }]
            }
        };
        if !same_or_within(&plugin, &eval_root) {
            fence.read_roots.extend(spell(&plugin));
            continue;
        }
        let mut here = plugin.clone();
        while here != eval_root {
            let Some(entries) = list(&here, here == plugin)? else { break };
            let mut next = None;
            for entry in entries {
                let path = here.join(entry.file_name());
                if same_or_within(&path, &eval_root) {
                    next = Some(path);
                    continue;
                }
                let kind = kind_of(&entry, "other");
                require_rule_safe(&path, "plugin entry")?;
                let name = entry.file_name().to_string_lossy().into_owned();
                if is_vcs(&name) || is_eval_dir(&path) || vcs_paths.contains(&path) {
                    continue;
                }
                if kind == "dir" {
                    if holds_results(&path) {
                        continue;
                    }
                    fence.read_roots.extend(spell(&path));
                } else if kind == "symlink" {
                    fence.read_roots.extend(spell(&path));
                } else if kind == "file" && !is_result_file(&name) && links(&path)? == 1 {
                    fence.read_files.extend(spell(&path));
                }
            }
            match next {
                Some(next) => here = next,
                None => break,
            }
        }
    }
    for (index, lexical) in case.plugin_dirs_under_test.iter().enumerate() {
        let plugin = plugins_real.get(index).cloned().unwrap_or_else(|| lexical.clone());
        if same_or_within(&plugin, &eval_root) {
            let spelled = lexical.join(relative(&plugin, &eval_root));
            if spelled != eval_root {
                fence.tree(&spelled)?;
            }
        }
    }
    // The eval root as the case directory spells it.
    let tail: Vec<String> = relative(&eval_root, &case_real).to_string_lossy().split('/').map(str::to_string).collect();
    let tail: Vec<String> = if tail == [String::new()] { vec![String::new()] } else { tail };
    let lexical_case: Vec<String> = resolve_lexically(&super::cwd(), &case.case_dir.to_string_lossy()).to_string_lossy().split('/').map(str::to_string).collect();
    if tail.len() < lexical_case.len()
        && tail.iter().enumerate().all(|(at, part)| key(part) == key(lexical_case.get(lexical_case.len() - tail.len() + at).map(String::as_str).unwrap_or("")))
    {
        let spelled = lexical_case[..lexical_case.len() - tail.len()].join("/");
        if spelled != eval_root.to_string_lossy() && !spelled.is_empty() {
            fence.tree(Path::new(&spelled))?;
        }
    }
    if matches!(platform(), "macos" | "windows" | "wsl") {
        let parts: Vec<String> = eval_root.to_string_lossy().split('/').map(str::to_string).collect();
        let head = parts[..parts.len().saturating_sub(segments.len())].join("/");
        let spelled = segments.iter().fold(PathBuf::from(if head.is_empty() { "/" } else { head.as_str() }), |acc, part| acc.join(part));
        if spelled != eval_root && ends_with(&eval_root, &segments) {
            fence.tree(&spelled)?;
        }
    }
    screen_eval(&mut fence, &eval_root)?;
    let mut pending: Vec<PathBuf> = if openings.iter().any(|dir| within(&eval_root, dir)) { vec![eval_root.clone()] } else { Vec::new() };
    if pending.is_empty() {
        fence.tree(&eval_root)?;
    }
    while let Some(dir) = pending.pop() {
        let entries = list(&dir, dir == eval_root)?.ok_or_else(|| unlistable(&dir, &eval_root))?;
        for entry in entries {
            let path = dir.join(entry.file_name());
            if in_opening(&path) {
                continue;
            }
            let kind = kind_of(&entry, "unknown");
            if kind == "dir" && above_opening(&path) {
                pending.push(path);
            } else if kind == "dir" || kind == "unknown" {
                fence.tree(&path)?;
            } else {
                fence.file(&path)?;
            }
        }
    }
    for dir in &add_real {
        let into_vcs = || {
            Refusal::new(
                format!("{label}: an add_dirs entry points into version-control metadata \u{2014} point it at the fixtures themselves"),
                "eval add_dir inside vcs dir",
            )
        };
        if dir.to_string_lossy().split('/').any(is_vcs) {
            return Err(into_vcs());
        }
        if vcs_paths.iter().any(|vcs| dir == vcs || strictly_inside(vcs, dir)) {
            return Err(into_vcs());
        }
        for denied in &fence.deny_paths {
            let same = |a: &Path, b: &Path| same_folded(a, b) || inside_folded(a, b);
            let exempt = same(&eval_root, denied)
                && !case_plugins.iter().any(|plugin| same(plugin, denied))
                && !vcs_paths.contains(denied)
                && !denied.to_string_lossy().split('/').any(is_vcs);
            if !exempt && (same_folded(dir, denied) || inside_folded(denied, dir)) {
                return Err(Refusal::new(
                    format!("{label}: an add_dirs entry points inside a directory that holds case definitions or version-control data of a plugin under test \u{2014} point it at the fixtures themselves"),
                    "eval add_dir inside fenced directory",
                ));
            }
        }
    }
    Ok(ReadScope {
        read_roots: dedup_paths(fence.read_roots.iter().map(|path| normalize(path))),
        read_files: dedup_paths(fence.read_files.iter().map(|path| normalize(path))),
        denies: fence.denies,
        deny_paths: dedup_paths(fence.deny_paths.iter().map(|path| normalize(path))),
    })
}

fn hard_linked_plugin_file(label: &str) -> Refusal {
    Refusal::new(
        format!("{label}: a file in the plugin has more than one name (a hard link) \u{2014} case definitions must not be reachable by another name; replace it with a copy"),
        "eval plugin contains hard-linked file",
    )
}

fn subdirectories(dir: &Path, label: &str) -> Result<Vec<PathBuf>, Refusal> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if missing_or_notdir(&error) => return Ok(Vec::new()),
        Err(error) => return Err(probe_failed(label, &error)),
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        match kind_of(&entry, "unknown") {
            "unknown" => return Err(probe_failed(label, &io::Error::other("unclassifiable directory entry"))),
            "dir" => out.push(entry.path()),
            _ => {}
        }
    }
    Ok(out)
}

fn bounded_eval_scan(
    top: &Path,
    list: &dyn Fn(&Path, bool) -> Result<Option<Vec<fs::DirEntry>>, Refusal>,
    unlistable: &dyn Fn(&Path, &Path) -> Refusal,
    is_eval_dir: &dyn Fn(&Path) -> bool,
) -> Result<Vec<PathBuf>, Refusal> {
    let mut out = Vec::new();
    let mut count = 0usize;
    let mut stack = vec![(top.to_path_buf(), 0usize)];
    while let Some((dir, depth)) = stack.pop() {
        let entries = list(&dir, dir == top)?.ok_or_else(|| unlistable(&dir, top))?;
        for entry in entries {
            let path = dir.join(entry.file_name());
            let kind = kind_of(&entry, "unknown");
            if kind != "dir" && kind != "symlink" && kind != "unknown" {
                continue;
            }
            count += 1;
            if count > SCAN_BUDGET || depth >= 12 {
                return Ok(vec![top.to_path_buf()]);
            }
            if is_eval_dir(&path) || kind != "dir" {
                out.push(path);
            } else {
                stack.push((path, depth + 1));
            }
        }
    }
    Ok(out)
}

struct Fence<'a> {
    label: &'a str,
    read_roots: Vec<PathBuf>,
    read_files: Vec<PathBuf>,
    denies: Vec<String>,
    deny_paths: Vec<PathBuf>,
    seen: HashSet<String>,
    spellings: Vec<(PathBuf, PathBuf)>,
    fenced_trees: Vec<PathBuf>,
}

impl Fence<'_> {
    fn rule_text(&self, path: &Path) -> Result<String, Refusal> {
        require_rule_safe(path, "plugin entry")?;
        Ok(rule_path(path))
    }

    fn spelled(&self, path: &Path) -> Vec<PathBuf> {
        let mut out = vec![path.to_path_buf()];
        for (canonical, lexical) in &self.spellings {
            if path == canonical || strictly_inside(canonical, path) {
                let rest = path.strip_prefix(canonical).map(Path::to_path_buf).unwrap_or_default();
                out.push(if rest.as_os_str().is_empty() { lexical.clone() } else { lexical.join(rest) });
            }
        }
        out
    }

    fn scopable(&self, path: &Path) -> Result<PathBuf, Refusal> {
        let mut here = path.to_path_buf();
        loop {
            if rule_safe(&here) {
                if here != path && self.fenced_trees.iter().any(|tree| here == *tree || strictly_inside(&here, tree)) {
                    require_rule_safe(path, "plugin entry")?;
                }
                return Ok(here);
            }
            let parent = dirname(&here);
            if parent == here {
                require_rule_safe(path, "plugin entry")?;
                return Ok(here);
            }
            here = parent;
        }
    }

    fn tree(&mut self, path: &Path) -> Result<(), Refusal> {
        let scoped = self.scopable(path)?;
        for spelling in self.spelled(&scoped) {
            if !self.seen.insert(format!("tree:{}", normalize(&spelling).display())) {
                continue;
            }
            let text = self.rule_text(&spelling)?;
            self.denies.push(format!("Read({text})"));
            self.denies.push(format!("Read({text}/**)"));
            self.deny_paths.push(spelling);
        }
        Ok(())
    }

    fn file(&mut self, path: &Path) -> Result<(), Refusal> {
        if !rule_safe(path) {
            let scoped = self.scopable(path)?;
            return self.tree(&scoped);
        }
        for spelling in self.spelled(path) {
            if !self.seen.insert(format!("file:{}", normalize(&spelling).display())) {
                continue;
            }
            let text = self.rule_text(&spelling)?;
            self.denies.push(format!("Read({text})"));
            self.deny_paths.push(spelling);
        }
        let _ = self.label;
        Ok(())
    }
}

pub(crate) const SHELL_UNCONFINED: &str = "A shell tool (Bash or PowerShell) was granted but this machine cannot confine it (no sandbox backend on this platform, or it is not installed), so the run was refused rather than run unconfined \u{2014} drop the shell grant, or on Linux/macOS install the backend.";

const CREDENTIAL_POINTER_VARS: &[&str] = &[
    "CLAUDE_ENV_FILE", "SSL_CLIENT_CERT", "REGISTRY_AUTH_FILE", "RCLONE_CONFIG", "SOPS_AGE_KEY_FILE", "ANSIBLE_VAULT_PASSWORD_FILE", "BOTO_CONFIG",
    "S3CMD_CONFIG", "HEX_HOME", "BUN_CONFIG_FILE", "GOENV", "HF_TOKEN_PATH", "HF_STORED_TOKENS_PATH", "HELM_REGISTRY_CONFIG",
    "HELM_REPOSITORY_CONFIG", "AWS_SHARED_CREDENTIALS_FILE", "AWS_CONFIG_FILE", "AWS_WEB_IDENTITY_TOKEN_FILE",
    "AWS_CONTAINER_AUTHORIZATION_TOKEN_FILE", "CLOUDSDK_CONFIG", "GOOGLE_APPLICATION_CREDENTIALS", "GOOGLE_GHA_CREDS_PATH",
    "AZURE_CLIENT_CERTIFICATE_PATH", "AZURE_FEDERATED_TOKEN_FILE", "AZURE_CONFIG_DIR", "KUBECONFIG", "DOCKER_CONFIG", "DOCKER_CERT_PATH",
    "NPM_CONFIG_GLOBALCONFIG", "NETRC", "NPM_CONFIG_USERCONFIG", "GH_CONFIG_DIR", "CLAUDE_CODE_CLIENT_KEY", "CLAUDE_CODE_CLIENT_CERT",
    "GIT_SSL_KEY", "GIT_SSL_CERT", "PIP_CLIENT_CERT", "PIP_CONFIG_FILE", "PGPASSFILE", "PGSERVICEFILE", "PGSSLKEY", "VAULT_CLIENT_KEY",
    "VAULT_CLIENT_CERT", "CONSUL_CLIENT_KEY", "CONSUL_CLIENT_CERT", "NOMAD_CLIENT_KEY", "NOMAD_CLIENT_CERT", "CONSUL_HTTP_TOKEN_FILE",
    "TF_CLI_CONFIG_FILE", "WGETRC", "GNUPGHOME", "CREDENTIALS_DIRECTORY", "ANTHROPIC_CONFIG_DIR", "CLAUDE_CODE_FEDERATION_CACHE_DIR",
    "ANTHROPIC_IDENTITY_TOKEN_FILE", "AZURE_AUTH_LOCATION", "CLOUDSDK_AUTH_CREDENTIAL_FILE_OVERRIDE", "CLOUDSDK_AUTH_ACCESS_TOKEN_FILE",
    "CLOUDSDK_AUTH_AUTHORIZATION_TOKEN_FILE",
];

const DIR_POINTER_VARS: &[&str] = &[
    "GNUPGHOME", "HEX_HOME", "CLOUDSDK_CONFIG", "AZURE_CONFIG_DIR", "DOCKER_CONFIG", "DOCKER_CERT_PATH", "GH_CONFIG_DIR", "ANTHROPIC_CONFIG_DIR",
    "CLAUDE_CODE_FEDERATION_CACHE_DIR", "CREDENTIALS_DIRECTORY",
];

const PROXY_VARS: &[&str] = &[
    "HTTPS_PROXY", "HTTP_PROXY", "ALL_PROXY", "NO_PROXY", "https_proxy", "http_proxy", "all_proxy", "no_proxy", "npm_config_http_proxy",
    "NPM_CONFIG_PROXY", "NPM_CONFIG_HTTPS_PROXY", "NPM_CONFIG_HTTP_PROXY", "YARN_PROXY", "YARN_HTTP_PROXY", "YARN_HTTPS_PROXY",
    "npm_config_proxy", "npm_config_https_proxy", "npm_config_noproxy", "GLOBAL_AGENT_HTTP_PROXY", "GLOBAL_AGENT_HTTPS_PROXY",
    "GLOBAL_AGENT_NO_PROXY", "DOCKER_HTTP_PROXY", "DOCKER_HTTPS_PROXY", "ELECTRON_GET_USE_PROXY", "CLOUDSDK_PROXY_TYPE",
    "CLOUDSDK_PROXY_ADDRESS", "CLOUDSDK_PROXY_PORT", "CLOUDSDK_PROXY_USERNAME", "CLOUDSDK_PROXY_PASSWORD", "FSSPEC_GCS",
];

const CA_BUNDLE_VARS: &[&str] = &[
    "SSL_CERT_FILE", "NODE_EXTRA_CA_CERTS", "REQUESTS_CA_BUNDLE", "CURL_CA_BUNDLE", "CLOUDSDK_CORE_CUSTOM_CA_CERTS_FILE", "HTTPLIB2_CA_CERTS",
    "AWS_CA_BUNDLE", "DENO_CERT", "CARGO_HTTP_CAINFO", "PIP_CERT", "GIT_SSL_CAINFO", "GRPC_DEFAULT_SSL_ROOTS_FILE_PATH", "NIX_SSL_CERT_FILE",
    "HEX_CACERTS_PATH",
];

const PROXY_PLACEHOLDERS: &[&str] = &["GH_TOKEN", "GITHUB_TOKEN", "AWS_ACCESS_KEY_ID", "AWS_SECRET_ACCESS_KEY", "CLOUDSDK_AUTH_ACCESS_TOKEN"];
const PROXY_INJECTED: &str = "proxy-injected";

const SECRET_DIRS: &[&str] = &[
    "/var/run/secrets", "/run/secrets", "/run/credentials", "/etc/kubernetes/pki", "/var/lib/kubelet/pki", "/var/lib/rancher/k3s/server/tls",
    "/var/kerberos/krb5/user",
];

const SYSTEM_GITCONFIGS: &[&str] = &[
    "/etc/gitconfig", "/opt/homebrew/etc/gitconfig", "/usr/local/etc/gitconfig", "/opt/local/etc/gitconfig",
    "/Library/Developer/CommandLineTools/usr/share/git-core/gitconfig", "/Applications/Xcode.app/Contents/Developer/usr/share/git-core/gitconfig",
];

const HOME_PROTECTED_DIRS: &[&str] = &[".vscode", ".idea", ".claude", ".husky", ".cargo", ".devcontainer", ".yarn", ".mvn", ".claude-science"];
const HOME_PROTECTED_FILES: &[&str] = &[
    ".gitconfig", ".gitmodules", ".bashrc", ".bash_profile", ".zshrc", ".zprofile", ".profile", ".zshenv", ".zlogin", ".zlogout",
    ".bash_login", ".bash_aliases", ".bash_logout", ".envrc", ".ripgreprc", ".mcp.json", ".claude.json", ".npmrc", ".yarnrc", ".yarnrc.yml",
    ".pnp.cjs", ".pnp.loader.mjs", ".pnp.js", ".pnp.data.json", ".pnpmfile.cjs", "bunfig.toml", ".bunfig.toml", ".bazelrc", ".bazelversion",
    ".bazeliskrc", ".pre-commit-config.yaml", "lefthook.yml", ".lefthook.yml", "lefthook.yaml", ".lefthook.yaml", "gradle-wrapper.properties",
    "maven-wrapper.properties", ".devcontainer.json", "pyrightconfig.json",
];

const CA_BUNDLE_MAX: u64 = 4_194_304;
const SANDBOX_SETTINGS_MAX: usize = 2_097_152;

fn managed_sandbox_weakness(sandboxes: &[Map<String, Value>], webfetch_domains: bool) -> Option<String> {
    let any = |test: &dyn Fn(&Map<String, Value>) -> bool| sandboxes.iter().any(test);
    let is_true = |object: &Map<String, Value>, key: &str| object.get(key) == Some(&Value::Bool(true));
    let is_false = |object: &Map<String, Value>, key: &str| object.get(key) == Some(&Value::Bool(false));
    let nested_true = |object: &Map<String, Value>, outer: &str, key: &str| {
        object.get(outer).and_then(Value::as_object).is_some_and(|inner| inner.get(key) == Some(&Value::Bool(true)))
    };
    let os = platform();
    if any(&|s| s.get("enabledPlatforms").and_then(Value::as_array).is_some_and(|list| !list.iter().any(|item| item.as_str() == Some(os)))) {
        return Some(format!("sandbox.enabledPlatforms excludes {os}"));
    }
    let checks: [(&dyn Fn(&Map<String, Value>) -> bool, &str); 12] = [
        (&|s| is_false(s, "enabled"), "sandbox.enabled is false"),
        (&|s| is_false(s, "failIfUnavailable"), "sandbox.failIfUnavailable is false (a missing backend would run the shell unconfined)"),
        (&|s| is_true(s, "allowUnsandboxedCommands"), "sandbox.allowUnsandboxedCommands is true"),
        (&|s| s.get("excludedCommands").and_then(Value::as_array).is_some_and(|list| !list.is_empty()), "sandbox.excludedCommands exempts commands"),
        (&|s| is_true(s, "autoAllowBashIfSandboxed"), "sandbox.autoAllowBashIfSandboxed would run commands the operator never granted"),
        (&|s| is_true(s, "enableWeakerNestedSandbox"), "sandbox.enableWeakerNestedSandbox exposes the host /proc"),
        (&|s| is_true(s, "enableWeakerNetworkIsolation"), "sandbox.enableWeakerNetworkIsolation loosens the egress lock"),
        (&|s| is_true(s, "allowAppleEvents"), "sandbox.allowAppleEvents removes macOS automation isolation"),
        (&|s| nested_true(s, "filesystem", "disabled"), "sandbox.filesystem.disabled turns filesystem confinement off"),
        (
            &|s| nested_true(s, "filesystem", "allowManagedReadPathsOnly"),
            "sandbox.filesystem.allowManagedReadPathsOnly would drop the sandbox's own directories from the readable set",
        ),
        (
            &|s| webfetch_domains && nested_true(s, "network", "allowManagedDomainsOnly"),
            "sandbox.network.allowManagedDomainsOnly means the WebFetch domains you granted cannot open the sandboxed shell's network on this machine",
        ),
        (&|s| is_true(s, "allowNestedUserNamespaces"), "sandbox.allowNestedUserNamespaces lets sandboxed commands get around file deny rules"),
    ];
    checks.iter().find(|(test, _)| any(*test)).map(|(_, why)| why.to_string())
}

fn pb(text: &str) -> PathBuf {
    PathBuf::from(text)
}

fn uid() -> u32 {
    #[cfg(unix)]
    {
        // SAFETY: getuid has no preconditions.
        unsafe { libc::getuid() }
    }
    #[cfg(not(unix))]
    0
}

fn anthropic_config_dir() -> Option<String> {
    crate::platform::anthropic_config_dir().map(|dir| dir.to_string_lossy().into_owned())
}

fn git_env_config_text() -> Result<String, Refusal> {
    let var = |name: &str| crate::runtime_env::var(name).ok();
    let count_text = var("GIT_CONFIG_COUNT").unwrap_or_else(|| "0".into());
    let count: i64 = count_text.trim().parse().map_err(|_| super::credentials::pointer_refusal("GIT_CONFIG_COUNT is not a count this can follow"))?;
    if !(0..=256).contains(&count) {
        return Err(super::credentials::pointer_refusal("GIT_CONFIG_COUNT is not a count this can follow"));
    }
    let mut lines: Vec<String> = Vec::new();
    let quoted = r"'([^']*(?:'\\[!'](?:'[^']*)?)*)'?";
    let pattern = regex::Regex::new(&format!("{quoted}(?:={quoted})?")).expect("valid");
    let unquote = |text: &str| regex::Regex::new(r"'\\(['!])'?").expect("valid").replace_all(text, "$1").into_owned();
    let parameters = var("GIT_CONFIG_PARAMETERS").unwrap_or_default();
    if !pattern.replace_all(&parameters, "").trim().is_empty() {
        return Err(super::credentials::pointer_refusal("GIT_CONFIG_PARAMETERS is not in a form this can follow"));
    }
    let mut push = |key: &str, value: &str| {
        if let Some(last) = key.rfind('.').filter(|at| *at > 0) {
            let section = &key[..key.find('.').unwrap_or(0)];
            lines.push(format!("[{section}]"));
            lines.push(format!("{} = {}", &key[last + 1..], serde_json::to_string(value).unwrap_or_default()));
        }
    };
    for found in pattern.captures_iter(&parameters) {
        let whole = unquote(&found[1]);
        let (key, value) = match found.get(2) {
            Some(value) => (whole.clone(), unquote(value.as_str())),
            None => match whole.find('=') {
                Some(at) => (whole[..at].to_string(), whole[at + 1..].to_string()),
                None => (whole.clone(), "true".to_string()),
            },
        };
        push(&key, &value);
    }
    for index in 0..count {
        let key = var(&format!("GIT_CONFIG_KEY_{index}")).unwrap_or_default();
        let value = var(&format!("GIT_CONFIG_VALUE_{index}")).unwrap_or_default();
        push(&key, &value);
    }
    Ok(lines.join("\n"))
}

pub(crate) fn write_shell_sandbox_settings(
    sandbox: &Sandbox,
    allowed: &[String],
    operator_allowed: &[String],
    case: &Case,
    env: &mut std::collections::BTreeMap<String, String>,
    wsl_mount_table: Option<&str>,
    precomputed: Option<(&[PathBuf], &ReadScope)>,
) -> Result<(), Refusal> {
    use super::credentials::{self as creds, ProbeKind};
    if !SHELL_TOOLS.iter().any(|shell| names_tool(allowed, shell)) {
        return Ok(());
    }
    let domains = dedup(operator_allowed.iter().filter_map(|rule| {
        let parsed = parse_rule(rule);
        (parsed.tool == WEB_FETCH).then_some(parsed.content).flatten().and_then(|content| content.strip_prefix("domain:").map(str::to_string))
    }));
    let mut sandboxes: Vec<Map<String, Value>> = Vec::new();
    if let Some(policy) = crate::managed_settings::resolve() {
        sandboxes.extend(policy.get("sandbox").and_then(Value::as_object).cloned());
    }
    for tier in crate::managed_settings::all_tiers() {
        sandboxes.extend(tier.get("sandbox").and_then(Value::as_object).cloned());
    }
    if let Some(why) = managed_sandbox_weakness(&sandboxes, !domains.is_empty()) {
        return Err(Refusal::new(format!("{SHELL_UNCONFINED} (this machine's managed settings: {why})"), "eval shell grant refused: managed policy suppresses the sandbox"));
    }
    let child = |name: &str| -> Option<String> {
        env.get(name).cloned().or_else(|| env.iter().find(|(key, _)| key.to_uppercase() == name).map(|(_, value)| value.clone()))
    };
    let host = |name: &str| crate::runtime_env::var(name).ok();
    let either = |name: &str| env.get(name).cloned().or_else(|| host(name));
    let home = home_dir();
    if is_fs_root(&home) {
        return Err(Refusal::new(
            "the operator's home directory is the filesystem root, so the Bash sandbox cannot exclude it \u{2014} a Bash-granting evaluation cannot run here (set HOME to a real home directory)",
            "eval shell grant refused: home is the filesystem root",
        ));
    }
    let windows_side = if platform() == "wsl" { wsl_windows_mounts(wsl_mount_table)? } else { Vec::new() };
    let fenced_dirs: Vec<PathBuf> = with_real_paths(&dedup_paths(case.plugin_dirs_under_test.iter().cloned().chain([case.case_dir.clone()])));
    let tmpdir_env = host("CLAUDE_CODE_TMPDIR").filter(|dir| !dir.is_empty());
    let mut roots: Vec<PathBuf> = vec![home.clone(), parent_unless_root(&home)];
    roots.extend(windows_side.iter().cloned());
    roots.push(sandbox.operator_config_dir.clone());
    roots.extend(fenced_dirs.iter().map(|dir| parent_unless_root(dir)));
    roots.push(dirname(&sandbox.root));
    roots.extend(shared_tmp_dirs());
    roots.push(crate::runtime_env::temp_dir());
    roots.push(pb(&child("XDG_RUNTIME_DIR").or_else(|| host("XDG_RUNTIME_DIR")).unwrap_or_default()));
    roots.push(pb(&child("CLAUDE_CODE_FEDERATION_CACHE_DIR").unwrap_or_default()));
    roots.push(tmpdir_env.as_ref().map(|dir| Path::new(dir).join(format!("claude-{}", uid()))).unwrap_or_default());
    roots.push(pb(tmpdir_env.as_deref().unwrap_or("")));
    for name in ["XDG_CONFIG_HOME", "XDG_DATA_HOME", "XDG_CACHE_HOME", "XDG_STATE_HOME"] {
        roots.push(pb(&host(name).unwrap_or_default()));
    }
    let roots: Vec<PathBuf> = dedup_paths(roots).into_iter().filter(|dir| !dir.as_os_str().is_empty() && crate::platform::is_absolute(dir) && !is_fs_root(dir)).collect();
    let deny_roots = {
        let roots = roots.clone();
        creds::with_probe_timeout(ProbeKind::Directory, move || Ok(with_real_paths(&roots)))?
    };
    if deny_roots.iter().any(|dir| has_glob_char(dir)) {
        return Err(Refusal::new(
            "the home, Claude config, temp, plugin-parent or case-parent directory on this machine has a glob character (* ? [ ]) in its path (as written or where it really points), so the Bash sandbox cannot exclude it \u{2014} a Bash-granting evaluation cannot run here",
            "eval shell grant refused: glob char in a sandbox deny root",
        ));
    }
    let (add_dirs_owned, scope_owned);
    let (add_dirs, scope): (&[PathBuf], &ReadScope) = match precomputed {
        Some((dirs, scope)) => (dirs, scope),
        None => {
            add_dirs_owned = add_dirs(case)?;
            scope_owned = read_scope(case, &add_dirs_owned)?;
            (&add_dirs_owned, &scope_owned)
        }
    };
    let deny_paths = dedup_paths(scope.deny_paths.iter().cloned());
    for path in &deny_paths {
        require_rule_safe(path, "eval deny path")?;
    }
    let owner_dirs = with_real_paths(&[home.clone(), sandbox.operator_config_dir.clone()]);
    let under_owner = |path: &Path| owner_dirs.iter().any(|dir| strictly_inside(dir, path));
    let tmp_bases: Vec<PathBuf> = shared_tmp_dirs().into_iter().chain([crate::runtime_env::temp_dir()]).collect();
    let under_tmp = |path: &Path| tmp_bases.iter().any(|dir| strictly_inside(dir, path));
    let reachable = |path: &Path| {
        !has_glob_char(path)
            && deny_roots.iter().any(|root| strictly_inside(root, path))
            && !deny_roots.iter().any(|root| root == path || strictly_inside(path, root))
            && (!under_tmp(path) || under_owner(path))
    };
    let path_var = child("PATH");
    let path_entries: Vec<String> = path_var.clone().unwrap_or_default().split(DELIMITER).filter(|entry| crate::platform::is_absolute(entry)).map(str::to_string).collect();
    let candidates: Vec<String> = path_entries.iter().filter(|entry| !under_tmp(Path::new(entry)) || under_owner(Path::new(entry))).cloned().collect();
    let real_path_dirs = creds::with_probe_timeout(ProbeKind::PathEntry, move || {
        Ok(candidates.iter().filter_map(|entry| crate::platform::canonicalize(entry).ok()).collect::<Vec<PathBuf>>())
    })?;
    let path_dirs: Vec<PathBuf> = real_path_dirs
        .into_iter()
        .filter(|dir| {
            reachable(dir)
                && !deny_paths.iter().any(|denied| same_folded(denied, dir) || inside_folded(denied, dir) || inside_folded(dir, denied))
                && !windows_side.iter().any(|mount| mount == dir || strictly_inside(mount, dir))
        })
        .collect();
    let mut readable_path_dirs: Vec<PathBuf> = {
        let dirs = path_dirs.clone();
        creds::with_probe_timeout(ProbeKind::PathEntry, move || Ok(dirs.into_iter().filter(|dir| fs::metadata(dir).is_ok_and(|meta| meta.is_dir())).collect()))?
    };
    let ca_pointers: Vec<PathBuf> = {
        let values: Vec<String> = CA_BUNDLE_VARS
            .iter()
            .filter_map(|name| child(name).map(|value| value.trim().to_string()))
            .filter(|value| !value.is_empty() && crate::platform::is_absolute(value) && (!under_tmp(Path::new(value)) || under_owner(Path::new(value))))
            .collect();
        let resolved = creds::with_probe_timeout(ProbeKind::CaBundle, move || {
            Ok(values
                .iter()
                .map(|value| {
                    let path = Path::new(value);
                    let parent = dirname(path);
                    crate::platform::canonicalize(&parent).unwrap_or(parent).join(basename(path))
                })
                .collect::<Vec<PathBuf>>())
        })?;
        dedup_paths(resolved.into_iter().filter(|path| reachable(path)))
    };
    let mut ca_bundles: Vec<PathBuf> = {
        let pointers = ca_pointers;
        let denied = deny_paths.clone();
        creds::with_probe_timeout(ProbeKind::CaBundle, move || {
            let private_key = regex::Regex::new(r"-----BEGIN [A-Z ]*PRIVATE KEY(?: BLOCK)?-----").expect("valid");
            let mut out = Vec::new();
            for path in pointers {
                let Ok(meta) = crate::platform::stat(&path) else { continue };
                if !meta.is_file() || nlink(&meta) != 1 || meta.len() > CA_BUNDLE_MAX {
                    continue;
                }
                if denied.iter().any(|denied| same_folded(denied, &path) || inside_folded(denied, &path)) {
                    continue;
                }
                let Ok(text) = fs::read_to_string(&path) else { continue };
                if text.contains("-----BEGIN CERTIFICATE-----") && !private_key.is_match(&text) {
                    out.push(path);
                }
            }
            Ok(out)
        })?
    };
    let profile_dir = child("ANTHROPIC_CONFIG_DIR")
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .or_else(|| host("ANTHROPIC_CONFIG_DIR").map(|value| value.trim().to_string()).filter(|value| !value.is_empty()))
        .or_else(anthropic_config_dir)
        .unwrap_or_default();
    let default_profile = xdg_config_home().join("anthropic");
    let profile_dirs: Vec<PathBuf> = dedup_paths([default_profile.clone(), pb(&profile_dir)].into_iter().filter(|dir| !dir.as_os_str().is_empty() && crate::platform::is_absolute(dir)));
    let profile = child("ANTHROPIC_PROFILE").or_else(|| host("ANTHROPIC_PROFILE"));
    let mut profile_files: Vec<PathBuf> = Vec::new();
    for dir in &profile_dirs {
        profile_files.extend(creds::anthropic_profile_files(dir, profile.as_deref())?);
    }
    let home_text = home.to_string_lossy().into_owned();
    let expand = |value: &str| -> String {
        if value == "~" || value.starts_with("~/") || value.starts_with("~\\") { format!("{home_text}{}", &value[1..]) } else { value.to_string() }
    };
    let mut all_env: Vec<(String, String)> = env.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
    all_env.extend(crate::runtime_env::vars());
    let values_of = |name: &str| -> Vec<String> {
        dedup(
            all_env
                .iter()
                .filter(|(key, _)| key.to_uppercase() == name)
                .flat_map(|(_, value)| if name == "KUBECONFIG" { value.split(DELIMITER).map(str::to_string).collect::<Vec<_>>() } else { vec![value.clone()] })
                .filter(|value| !(name == "GOENV" && value.trim() == "off"))
                .collect::<Vec<String>>(),
        )
    };
    let pointer_values: Vec<String> = CREDENTIAL_POINTER_VARS.iter().flat_map(|name| values_of(name)).map(|value| expand(&value)).collect();
    if pointer_values.iter().any(|value| !value.trim().is_empty() && !crate::platform::is_absolute(value.trim())) {
        return Err(creds::pointer_refusal(
            "a credentials pointer variable (AWS_CONFIG_FILE, GOOGLE_APPLICATION_CREDENTIALS, ANTHROPIC_CONFIG_DIR and the like) holds a relative path",
        ));
    }
    let absolute = |text: &str| !text.is_empty() && crate::platform::is_absolute(text);
    let pointer_or = |name: &str, fallback: String| -> Result<String, Refusal> {
        let value = either(name).map(|value| value.trim().to_string()).filter(|value| !value.is_empty()).unwrap_or(fallback);
        let value = expand(&value);
        if !crate::platform::is_absolute(&value) {
            return Err(creds::pointer_refusal(&format!("{name} holds a relative path")));
        }
        Ok(value)
    };
    let both = |name: &str, fallback: String| -> Result<Vec<String>, Refusal> {
        Ok(dedup([fallback.clone(), pointer_or(name, fallback)?].into_iter().filter(|value| absolute(value)).collect::<Vec<String>>()))
    };
    let named = |name: &str| -> Result<Vec<String>, Refusal> {
        let Some(value) = either(name).map(|value| value.trim().to_string()).filter(|value| !value.is_empty()) else { return Ok(Vec::new()) };
        let value = expand(&value);
        if !crate::platform::is_absolute(&value) {
            return Err(creds::pointer_refusal(&format!("{name} holds a relative path")));
        }
        Ok(vec![value])
    };
    let at = |base: &Path, parts: &[&str]| -> String { parts.iter().fold(base.to_path_buf(), |acc, part| acc.join(part)).to_string_lossy().into_owned() };
    let me = home.as_path();
    let mut aws_files = both("AWS_CONFIG_FILE", at(me, &[".aws", "config"]))?;
    aws_files.extend(both("AWS_SHARED_CREDENTIALS_FILE", at(me, &[".aws", "credentials"]))?);
    let gcloud_dir = pointer_or("CLOUDSDK_CONFIG", at(me, &[".config", "gcloud"]))?;
    let gcloud_dirs = both("CLOUDSDK_CONFIG", at(me, &[".config", "gcloud"]))?;
    let mut gcp_files: Vec<String> = named("GOOGLE_APPLICATION_CREDENTIALS")?;
    gcp_files.extend(named("CLOUDSDK_AUTH_CREDENTIAL_FILE_OVERRIDE")?);
    gcp_files.extend(gcloud_dirs.iter().map(|dir| at(Path::new(dir), &["application_default_credentials.json"])));
    let gcp_files: Vec<String> = gcp_files.into_iter().filter(|value| absolute(value)).collect();
    let azure_dir = pointer_or("AZURE_CONFIG_DIR", at(me, &[".azure"]))?;
    let gcloud_root = named("CLOUDSDK_ROOT_DIR")?.into_iter().next();
    let xdg = xdg_config_home();
    let ue = xdg.as_path();
    let mut prefixes: Vec<String> = values_of("NPM_CONFIG_PREFIX");
    prefixes.extend(either("PREFIX"));
    let prefixes: Vec<String> = dedup(prefixes.into_iter().map(|value| value.trim().to_string()).filter(|value| !value.is_empty()).map(|value| expand(&value)).collect::<Vec<String>>());
    if prefixes.iter().any(|prefix| !crate::platform::is_absolute(prefix)) {
        return Err(creds::pointer_refusal("an npm prefix variable holds a relative path"));
    }
    let mut pg_service: Vec<String> = named("PGSYSCONFDIR")?.iter().map(|dir| at(Path::new(dir), &["pg_service.conf"])).collect();
    pg_service.extend(
        [
            "/etc/postgresql-common/pg_service.conf",
            "/etc/pg_service.conf",
            "/usr/local/etc/postgresql/pg_service.conf",
            "/opt/homebrew/etc/postgresql/pg_service.conf",
            "/opt/local/etc/postgresql/pg_service.conf",
        ]
        .map(str::to_string),
    );
    let coursier = || -> Result<Vec<String>, Refusal> {
        let Some(value) = either("COURSIER_CREDENTIALS").map(|value| value.trim().to_string()).filter(|value| !value.is_empty()) else { return Ok(Vec::new()) };
        if value.contains(['\r', '\n']) || regex::Regex::new(r"^[^/]*=").expect("valid").is_match(&value) {
            return Ok(Vec::new());
        }
        let mut path = value.clone();
        if value.to_lowercase().starts_with("file:") {
            path = reqwest::Url::parse(&value)
                .ok()
                .filter(|url| url.scheme() == "file" && url.host_str().is_none_or(|host| host.is_empty() || host == "localhost"))
                .and_then(|url| url.to_file_path().ok())
                .map(|path| path.to_string_lossy().into_owned())
                .ok_or_else(|| creds::pointer_refusal("COURSIER_CREDENTIALS holds a file: URL that is not a local path"))?;
        } else if regex::Regex::new(r"(?i)^[a-z][a-z0-9+.-]*://").expect("valid").is_match(&value) {
            return Ok(Vec::new());
        }
        if !crate::platform::is_absolute(&path) {
            return Err(creds::pointer_refusal("COURSIER_CREDENTIALS holds a relative path"));
        }
        Ok(vec![path])
    };
    let get_env = |name: &str| either(name);
    let mut files: Vec<String> = Vec::new();
    for dir in both("DOCKER_CONFIG", at(me, &[".docker"]))? {
        files.extend([at(Path::new(&dir), &["config.json"]), at(Path::new(&dir), &["contexts"]), at(Path::new(&dir), &["key.pem"])]);
    }
    files.extend(both("DOCKER_CERT_PATH", at(me, &[".docker"]))?.iter().map(|dir| at(Path::new(dir), &["key.pem"])));
    let mut gh_dirs = vec![at(me, &[".config", "gh"])];
    gh_dirs.extend(both("GH_CONFIG_DIR", at(ue, &["gh"]))?);
    files.extend(dedup(gh_dirs).iter().map(|dir| at(Path::new(dir), &["hosts.yml"])));
    files.extend(both("NETRC", at(me, &[".netrc"]))?);
    files.extend(both("NPM_CONFIG_USERCONFIG", at(me, &[".npmrc"]))?);
    files.extend(both("NPM_CONFIG_GLOBALCONFIG", "/usr/local/etc/npmrc".into())?);
    files.extend(["/opt/homebrew/etc/npmrc", "/usr/etc/npmrc", "/etc/npmrc"].map(str::to_string));
    files.extend(prefixes.iter().map(|prefix| at(Path::new(prefix), &["etc", "npmrc"])));
    files.extend([at(me, &[".vault-token"]), at(me, &[".boto"]), "/etc/boto.cfg".into(), at(me, &[".s3cfg"])]);
    for entry in either("BOTO_PATH").unwrap_or_default().split(DELIMITER).map(str::trim).filter(|entry| !entry.is_empty()) {
        let path = expand(entry);
        if !crate::platform::is_absolute(&path) {
            return Err(creds::pointer_refusal("BOTO_PATH names a relative path"));
        }
        files.push(path);
    }
    files.extend([
        at(ue, &["sops", "age", "keys.txt"]),
        at(me, &[".config", "sops", "age", "keys.txt"]),
        at(me, &["Library", "Application Support", "sops", "age", "keys.txt"]),
        at(me, &[".vault_pass.txt"]),
    ]);
    files.extend(creds::ansible_vault_files(&get_env, &home_text, &super::cwd())?);
    files.extend(creds::ssh_command_files(&either("GIT_SSH_COMMAND").unwrap_or_default(), &home_text, 0)?);
    files.extend([at(me, &[".yarnrc.yml"]), at(me, &[".yarnrc"]), at(me, &[".bunfig.toml"]), at(ue, &[".bunfig.toml"])]);
    for dir in named("HF_HOME")? {
        files.extend([at(Path::new(&dir), &["token"]), at(Path::new(&dir), &["stored_tokens"])]);
    }
    files.push(at(ue, &["containers", "auth.json"]));
    files.extend(named("XDG_RUNTIME_DIR")?.iter().map(|dir| at(Path::new(dir), &["containers", "auth.json"])));
    for dir in both("CARGO_HOME", at(me, &[".cargo"]))? {
        files.extend([at(Path::new(&dir), &["credentials.toml"]), at(Path::new(&dir), &["credentials"])]);
    }
    let mut composer = vec![at(ue, &["composer"]), at(me, &[".composer"])];
    composer.extend(both("COMPOSER_HOME", at(me, &[".config", "composer"]))?);
    files.extend(dedup(composer).iter().map(|dir| at(Path::new(dir), &["auth.json"])));
    files.extend(both("GRADLE_USER_HOME", at(me, &[".gradle"]))?.iter().map(|dir| at(Path::new(dir), &["gradle.properties"])));
    files.extend([at(me, &[".m2", "settings.xml"]), at(me, &[".m2", "settings-security.xml"])]);
    files.extend(creds::jvm_build_stores(&get_env)?);
    files.extend(named("M2_HOME")?.iter().map(|dir| at(Path::new(dir), &["conf", "settings.xml"])));
    files.extend(named("MAVEN_HOME")?.iter().map(|dir| at(Path::new(dir), &["conf", "settings.xml"])));
    let lein = named("LEIN_HOME")?;
    let lein = if lein.is_empty() { vec![at(me, &[".lein"])] } else { lein };
    for dir in lein {
        files.extend(["profiles.clj", "credentials.clj", "credentials.clj.gpg"].map(|name| at(Path::new(&dir), &[name])));
    }
    files.extend(named("BUNDLE_CONFIG")?);
    files.extend(named("BUNDLE_USER_CONFIG")?);
    files.extend(named("BUNDLE_USER_HOME")?.iter().map(|dir| at(Path::new(dir), &["config"])));
    files.push(at(me, &[".bundle", "config"]));
    files.extend(named("BUNDLE_APP_CONFIG")?.iter().map(|dir| at(Path::new(dir), &["config"])));
    files.extend(["/usr/local/bundle/config".to_string(), at(me, &[".gem", "credentials"]), at(me, &[".local", "share", "gem", "credentials"])]);
    let mut helm = both("HELM_CONFIG_HOME", at(ue, &["helm"]))?;
    helm.push(at(me, &["Library", "Preferences", "helm"]));
    for dir in helm {
        files.extend([at(Path::new(&dir), &["registry", "config.json"]), at(Path::new(&dir), &["repositories.yaml"])]);
    }
    files.extend([at(me, &[".nuget", "NuGet", "NuGet.Config"]), at(me, &[".config", "NuGet", "NuGet.Config"]), at(ue, &["NuGet", "NuGet.Config"])]);
    for name in ["KRB5CCNAME", "KRB5_KTNAME", "KRB5_CLIENT_KTNAME"] {
        files.extend(creds::kerberos_locator(either(name).as_deref())?);
    }
    files.extend(creds::krb5_files(either("KRB5_CONFIG").as_deref())?);
    files.extend([
        at(me, &[".pypirc"]),
        at(ue, &["pypoetry", "auth.toml"]),
        at(me, &["Library", "Application Support", "pypoetry", "auth.toml"]),
        at(me, &[".condarc"]),
    ]);
    for dir in ["/etc/conda".to_string(), "/var/lib/conda".to_string(), at(ue, &["conda"]), at(me, &[".config", "conda"]), at(me, &[".conda"])] {
        files.extend([".condarc", "condarc", "condarc.d"].map(|name| at(Path::new(&dir), &[name])));
    }
    files.extend(named("CONDARC")?);
    files.extend(named("POETRY_CONFIG_DIR")?.iter().map(|dir| at(Path::new(dir), &["auth.toml"])));
    files.push(at(ue, &["uv", "uv.toml"]));
    files.extend(named("UV_CONFIG_FILE")?);
    files.push(at(me, &[".sbt", ".credentials"]));
    files.extend(named("SBT_CREDENTIALS")?);
    files.extend([
        at(me, &[".ivy2", ".credentials"]),
        at(ue, &["coursier", "credentials.properties"]),
        at(me, &["Library", "Preferences", "Coursier", "credentials.properties"]),
    ]);
    files.extend(named("COURSIER_CONFIG_DIR")?.iter().map(|dir| at(Path::new(dir), &["credentials.properties"])));
    files.extend(coursier()?);
    files.extend([
        at(ue, &["rclone", "rclone.conf"]),
        at(me, &[".config", "rclone", "rclone.conf"]),
        at(me, &[".rclone.conf"]),
        at(me, &[".pgpass"]),
        at(me, &[".pg_service.conf"]),
    ]);
    let mut service_files: Vec<PathBuf> = vec![me.join(".pg_service.conf")];
    service_files.extend(named("PGSERVICEFILE")?.iter().map(PathBuf::from));
    service_files.extend(pg_service.iter().map(PathBuf::from));
    files.extend(creds::pg_service_files(&service_files)?);
    files.extend(pg_service.iter().cloned());
    files.extend(named("SYSTEM_WGETRC")?);
    files.extend(["/etc/wgetrc", "/usr/local/etc/wgetrc", "/opt/homebrew/etc/wgetrc", "/opt/local/etc/wgetrc"].map(str::to_string));
    files.extend([
        at(me, &[".postgresql", "postgresql.key"]),
        at(me, &[".terraformrc"]),
        at(me, &[".terraform.d", "credentials.tfrc.json"]),
        at(me, &[".wgetrc"]),
        at(ue, &["curlrc"]),
        at(ue, &["pip", "pip.conf"]),
        at(me, &[".pip", "pip.conf"]),
        at(me, &["Library", "Application Support", "pip", "pip.conf"]),
        "/etc/pip.conf".into(),
        "/etc/xdg/pip/pip.conf".into(),
    ]);
    files.extend(both("CURL_HOME", home_text.clone())?.iter().map(|dir| at(Path::new(dir), &[".curlrc"])));
    if let Some(root) = gcloud_root.as_ref().filter(|root| crate::platform::is_absolute(root)) {
        files.push(at(Path::new(root), &["properties"]));
    }
    files.extend([
        at(me, &[".git-credentials"]),
        at(me, &[".config", "git", "credentials"]),
        at(ue, &["git", "credentials"]),
        at(me, &[".kube", "cache", "kubelogin"]),
        at(me, &[".kube", "cache", "oidc-login"]),
    ]);
    let files: Vec<String> = files.into_iter().filter(|value| absolute(value)).collect();
    let shell_path: Vec<String> = child("PATH").unwrap_or_default().split(DELIMITER).filter(|entry| crate::platform::is_absolute(entry)).map(str::to_string).collect();
    let keychain = {
        let dirs = shell_path.clone();
        creds::with_probe_timeout(ProbeKind::PathEntry, move || creds::keychain_helpers(&dirs))?
    };
    let mut kubeconfigs = vec![at(me, &[".kube", "config"])];
    kubeconfigs.extend(either("KUBECONFIG").unwrap_or_default().split(DELIMITER).map(str::to_string));
    let mut kube_paths = Vec::new();
    for entry in kubeconfigs {
        let entry = expand(entry.trim());
        if entry.is_empty() {
            continue;
        }
        if !crate::platform::is_absolute(&entry) {
            return Err(creds::pointer_refusal("KUBECONFIG names a relative path"));
        }
        kube_paths.push(entry);
    }
    let kube_paths = dedup(kube_paths);
    let mut git_globals: Vec<String> = Vec::new();
    for name in ["GIT_CONFIG_GLOBAL", "GIT_CONFIG_SYSTEM"] {
        if let Some(value) = either(name).map(|value| value.trim().to_string()).filter(|value| !value.is_empty()) {
            if !crate::platform::is_absolute(&value) {
                return Err(creds::pointer_refusal(&format!("{name} holds a relative path")));
            }
            git_globals.push(value);
        }
    }
    let mut config_reads: Vec<String> = creds::ssh_config_files(&home.join(".ssh").join("config"), &home_text, 0, None)?;
    config_reads.extend(creds::ssh_config_files(Path::new("/etc/ssh/ssh_config"), &home_text, 0, Some(Path::new("/etc/ssh")))?);
    let mut gitconfigs = vec![at(me, &[".gitconfig"]), at(ue, &["git", "config"])];
    gitconfigs.extend(git_globals);
    gitconfigs.extend(SYSTEM_GITCONFIGS.iter().map(|s| s.to_string()));
    for path in dedup(gitconfigs) {
        config_reads.extend(creds::gitconfig_files(Some(Path::new(&path)), &home_text, 0, None)?);
    }
    config_reads.extend(creds::gitconfig_files(None, &home_text, 0, Some(&git_env_config_text()?))?);
    let goauth = creds::goauth_files(either("GOAUTH").as_deref(), &home_text, &shell_path)?;
    let kube: Vec<creds::KubeFiles> = kube_paths.iter().map(|path| creds::kubeconfig_files(Path::new(path))).collect::<Result<_, _>>()?;
    let programs: HashSet<String> = kube.iter().flat_map(|files| files.exec_files.iter().cloned()).chain(goauth.programs.iter().cloned()).collect();
    let mut followed: Vec<String> = kube.iter().flat_map(|files| files.files.iter().chain(files.exec_files.iter()).cloned()).collect();
    followed.extend(config_reads);
    followed.extend(goauth.stores.iter().cloned());
    followed.extend(goauth.programs.iter().cloned());
    for path in &aws_files {
        followed.extend(creds::aws_config_files(Path::new(path))?);
    }
    for path in &gcp_files {
        followed.extend(creds::gcp_credential_files(Path::new(path))?);
    }
    for dir in &gcloud_dirs {
        let found = creds::gcloud_property_files(Path::new(dir), gcloud_root.as_deref())?;
        followed.extend(found.overrides.iter().cloned());
        followed.extend(found.token_files.iter().cloned());
        for path in &found.overrides {
            followed.extend(creds::gcp_credential_files(Path::new(path))?);
        }
    }
    for dir in both("AZURE_CONFIG_DIR", at(me, &[".azure"]))? {
        followed.extend(creds::azure_principal_files(Path::new(&dir))?);
    }
    let profile_texts: Vec<String> = profile_files.iter().map(|path| path.to_string_lossy().into_owned()).collect();
    let profile_dir_texts: Vec<String> = profile_dirs.iter().map(|path| path.to_string_lossy().into_owned()).collect();
    let mut sensitive: Vec<String> = pointer_values.clone();
    sensitive.extend(pointer_values.iter().map(|value| value.trim().to_string()));
    sensitive.extend(profile_dir_texts.iter().cloned());
    sensitive.extend(aws_files.iter().cloned());
    sensitive.extend(gcp_files.iter().cloned());
    sensitive.extend(profile_texts.iter().cloned());
    sensitive.extend(files.iter().cloned());
    sensitive.extend(keychain.iter().cloned());
    sensitive.extend(kube_paths.iter().cloned());
    sensitive.extend(followed.iter().cloned());
    let sensitive: Vec<String> = dedup(sensitive.into_iter().filter(|value| absolute(value) && value != creds::NULL_DEVICE).collect::<Vec<String>>());
    let file_pointers: Vec<String> = CREDENTIAL_POINTER_VARS.iter().filter(|name| !DIR_POINTER_VARS.contains(name)).flat_map(|name| values_of(name)).collect();
    let mut parent_denied: HashSet<String> = HashSet::new();
    for value in file_pointers.iter().chain(file_pointers.iter().map(|value| value.trim().to_string()).collect::<Vec<_>>().iter()).chain(profile_texts.iter()) {
        if absolute(value) {
            parent_denied.insert(value.clone());
        }
    }
    for value in followed.iter().filter(|value| !programs.contains(*value)) {
        if absolute(value) {
            parent_denied.insert(value.clone());
        }
    }
    let skip = |list: &[&str]| list.iter().map(|s| s.to_string()).collect::<Vec<String>>();
    let mut stores: Vec<(String, String, Vec<String>, Vec<String>)> = vec![
        (at(me, &[".aws"]), "AWS (~/.aws)".into(), skip(creds::STORE_SKIP_NONE), skip(creds::STORE_SKIP_NONE)),
        (at(me, &[".config", "gcloud"]), "gcloud (~/.config/gcloud)".into(), skip(creds::STORE_SKIP_CLOUD), skip(creds::STORE_SKIP_NONE)),
        (gcloud_dir.clone(), "gcloud (CLOUDSDK_CONFIG)".into(), skip(creds::STORE_SKIP_CLOUD), skip(creds::STORE_SKIP_NONE)),
        (at(me, &[".azure"]), "Azure CLI (~/.azure)".into(), skip(creds::STORE_SKIP_CLOUD), skip(creds::STORE_SKIP_NONE)),
        (azure_dir.clone(), "Azure CLI (AZURE_CONFIG_DIR)".into(), skip(creds::STORE_SKIP_CLOUD), skip(creds::STORE_SKIP_NONE)),
        (default_profile.to_string_lossy().into_owned(), "Anthropic profile (default)".into(), skip(creds::STORE_SKIP_CLOUD), skip(creds::STORE_SKIP_NONE)),
        (at(me, &[".ssh"]), "SSH (~/.ssh)".into(), skip(creds::STORE_SKIP_SSH), skip(creds::STORE_SKIP_NONE)),
    ];
    for dir in both("GNUPGHOME", at(me, &[".gnupg"]))? {
        stores.push((dir, "GnuPG (~/.gnupg, GNUPGHOME)".into(), skip(creds::STORE_SKIP_GNUPG), skip(creds::STORE_SKIP_NONE)));
    }
    for dir in both("DOCKER_CONFIG", at(me, &[".docker"]))? {
        stores.push((dir, "Docker (~/.docker, DOCKER_CONFIG)".into(), skip(creds::STORE_SKIP_DOCKER), skip(creds::STORE_SKIP_DOCKER_ROOT)));
    }
    stores.push((at(me, &[".kube"]), "Kubernetes (~/.kube)".into(), skip(creds::STORE_SKIP_KUBE), skip(creds::STORE_SKIP_NONE)));
    stores.push((profile_dir.clone(), "Anthropic profile (ANTHROPIC_CONFIG_DIR)".into(), skip(creds::STORE_SKIP_CLOUD), skip(creds::STORE_SKIP_NONE)));
    stores.push((
        either("CLAUDE_CODE_FEDERATION_CACHE_DIR").map(|value| value.trim().to_string()).unwrap_or_default(),
        "federation token cache (CLAUDE_CODE_FEDERATION_CACHE_DIR)".into(),
        skip(creds::STORE_SKIP_NONE),
        skip(creds::STORE_SKIP_NONE),
    ));
    let mut merged: Vec<(String, String, Vec<String>, Vec<String>)> = Vec::new();
    for (dir, label, skipped, at_root) in stores {
        if !absolute(&dir) {
            continue;
        }
        match merged.iter_mut().find(|(known, ..)| *known == dir) {
            Some((_, _, known_skipped, known_root)) => {
                let kept: Vec<String> = skipped.iter().filter(|name| known_skipped.contains(name)).cloned().collect();
                let root: Vec<String> =
                    skipped.iter().chain(at_root.iter()).filter(|name| known_skipped.contains(name) || known_root.contains(name)).cloned().collect();
                *known_skipped = dedup(kept);
                *known_root = dedup(root);
            }
            None => merged.push((dir, label, skipped, at_root)),
        }
    }
    let mut store_links: Vec<PathBuf> = Vec::new();
    for (dir, label, skipped, at_root) in &merged {
        let (dir, label, skipped, at_root) = (PathBuf::from(dir), label.clone(), skipped.clone(), at_root.clone());
        if let Some(link) = creds::with_probe_timeout(ProbeKind::CredentialStore, move || creds::credential_store_link(&dir, &label, &skipped, &at_root))? {
            store_links.push(link);
        }
    }
    let store_dirs: Vec<PathBuf> = merged.iter().map(|(dir, ..)| PathBuf::from(dir)).collect();
    let mut store_cover = with_real_paths(&store_dirs);
    store_cover.extend(store_links.iter().cloned());
    let covered = |path: &Path| store_cover.iter().any(|store| store == path || strictly_inside(store, path) || strictly_inside(path, store));
    readable_path_dirs.retain(|dir| !covered(dir));
    ca_bundles.retain(|path| !covered(path));
    let readable: Vec<PathBuf> = [sandbox.home.clone(), sandbox.tmp_dir.clone()]
        .into_iter()
        .chain(case.plugin_dirs.iter().cloned())
        .chain(add_dirs.iter().cloned())
        .chain(readable_path_dirs.iter().cloned())
        .chain(ca_bundles.iter().cloned())
        .collect();
    let readable_real: Vec<PathBuf> = readable.iter().map(|path| crate::platform::canonicalize(path).unwrap_or_else(|_| path.clone())).collect();
    let mut deny_files: Vec<PathBuf> = Vec::new();
    for value in &sensitive {
        let path = PathBuf::from(value);
        let exempt = roots.iter().any(|root| strictly_inside(root, &path)) && !readable.iter().any(|dir| *dir == path || strictly_inside(dir, &path));
        let target = creds::link_target(&path);
        if matches!(&target, creds::LinkTarget::At(at) if at == Path::new(creds::NULL_DEVICE)) {
            if !exempt {
                deny_files.push(path.clone());
                deny_files.push(creds::real_parent_join(&path));
            }
            continue;
        }
        let parent_of = |at: &Path| {
            let parent = dirname(at);
            (!is_root(&dirname(&parent)) || dirname(&parent) != parent).then_some(parent)
        };
        if !exempt {
            deny_files.push(path.clone());
            if let creds::LinkTarget::At(real) = &target {
                if *real != path {
                    deny_files.push(real.clone());
                }
            }
            if parent_denied.contains(value) {
                for at in std::iter::once(path.clone()).chain(match &target {
                    creds::LinkTarget::At(real) => Some(real.clone()),
                    _ => None,
                }) {
                    let parent = dirname(&at);
                    if !is_root(&dirname(&parent)) || parent_of(&at).is_none() {
                        if !is_root(&dirname(&parent)) {
                            deny_files.push(parent);
                        }
                    }
                }
            }
            continue;
        }
        match &target {
            creds::LinkTarget::Absent => continue,
            creds::LinkTarget::Unknown => deny_files.push(path.clone()),
            creds::LinkTarget::At(real) => {
                if !deny_roots.iter().any(|root| strictly_inside(root, real)) || readable_real.iter().any(|dir| dir == real || strictly_inside(dir, real)) {
                    deny_files.push(path.clone());
                    if *real != path {
                        deny_files.push(real.clone());
                        let parent = dirname(real);
                        if parent_denied.contains(value) && !is_root(&dirname(&parent)) && !deny_roots.iter().any(|root| strictly_inside(root, &parent)) {
                            deny_files.push(parent);
                        }
                    }
                }
            }
        }
    }
    if deny_files.iter().chain(deny_roots.iter()).chain(store_links.iter()).any(|path| has_glob_char(path)) {
        return Err(Refusal::new(
            "a cloud credential file path in this environment (AWS_SHARED_CREDENTIALS_FILE, GOOGLE_APPLICATION_CREDENTIALS and the like) has a glob character (* ? [ ]) in it, so the Bash sandbox cannot exclude it \u{2014} a Bash-granting evaluation cannot run here",
            "eval shell grant refused: glob char in a credential file path",
        ));
    }
    let mut tmp_write_denies: Vec<PathBuf> = shared_tmp_dirs();
    let mut socket_denies: Vec<PathBuf> = Vec::new();
    if platform() == "macos" {
        let parent = dirname(&sandbox.root);
        let spelled: Vec<(PathBuf, PathBuf)> = {
            let dirs = shared_tmp_dirs();
            creds::with_probe_timeout(ProbeKind::Directory, move || {
                Ok(dirs.into_iter().map(|dir| {
                    let real = crate::platform::canonicalize(&dir).unwrap_or_else(|_| dir.clone());
                    (dir, real)
                }).collect::<Vec<_>>())
            })?
        };
        let hosts = |(dir, real): &(PathBuf, PathBuf)| *dir == parent || *real == parent;
        tmp_write_denies = spelled.iter().filter(|pair| !hosts(pair)).map(|(dir, _)| dir.clone()).collect();
        let hosting: Vec<&(PathBuf, PathBuf)> = spelled.iter().filter(|pair| hosts(pair)).collect();
        let id = uid();
        let names = [format!("claude-{id}"), format!("cc-daemon-{id}"), "cc-socks".to_string(), format!("cc-socks-{id}")];
        let tmpdir_sockets: Vec<PathBuf> = match &tmpdir_env {
            Some(dir) => {
                let real = real_dir_spelling(Path::new(dir));
                dedup_paths([PathBuf::from(dir), real])
                    .into_iter()
                    .flat_map(|base| [format!("claude-{id}"), "cc-socks".to_string()].map(|name| base.join(name)))
                    .collect()
            }
            None => Vec::new(),
        };
        let mut sockets: Vec<PathBuf> = Vec::new();
        for (dir, real) in &hosting {
            for base in dedup_paths([dir.clone(), real.clone()]) {
                sockets.extend(names.iter().map(|name| base.join(name)));
            }
        }
        sockets.extend(tmpdir_sockets.into_iter().filter(|path| hosting.iter().any(|(dir, real)| strictly_inside(dir, path) || strictly_inside(real, path))));
        socket_denies = dedup_paths(sockets);
    }
    let settings_list = |paths: Vec<PathBuf>| -> Vec<Value> { paths.iter().map(|path| Value::String(settings_path(path))).collect() };
    let mut deny_write: Vec<PathBuf> = tmp_write_denies;
    deny_write.extend(socket_denies);
    deny_write.push(sandbox.config_dir.clone());
    deny_write.push(sandbox.out_dir.clone());
    deny_write.extend(fenced_dirs.iter().cloned());
    deny_write.extend(scope.deny_paths.iter().cloned());
    deny_write.extend([sandbox.home.join(".config").join("git"), sandbox.home.join(".config").join("glab-cli"), sandbox.home.join(".local").join("lib")]);
    deny_write.extend(dedup_paths(super::env::SSO_CACHE_DIRS.iter().flat_map(|dir| [sandbox.home.join(dir), dirname(&sandbox.home.join(dir))])));
    deny_write.extend(GIT_PROTECTED.iter().map(|name| sandbox.home.join(".git").join(name)));
    deny_write.push(sandbox.cwd.join(PUBLISH_DIR));
    deny_write.extend(HOME_PROTECTED_DIRS.iter().map(|name| sandbox.home.join(name)));
    deny_write.extend(HOME_PROTECTED_FILES.iter().map(|name| sandbox.home.join(name)));
    let mut deny_read: Vec<PathBuf> = deny_roots.clone();
    let mut secrets: Vec<PathBuf> = SECRET_DIRS.iter().map(PathBuf::from).collect();
    #[cfg(unix)]
    secrets.push(PathBuf::from(format!("/run/user/{}", uid())));
    deny_read.extend(with_real_paths(&secrets));
    deny_read.extend(store_links.iter().cloned());
    deny_read.push(sandbox.config_dir.clone());
    deny_read.push(sandbox.out_dir.clone());
    deny_read.extend(super::env::SSO_CACHE_DIRS.iter().map(|dir| sandbox.home.join(dir)));
    deny_read.extend(deny_paths.iter().cloned());
    let mut allow_read: Vec<PathBuf> = vec![sandbox.home.clone(), sandbox.tmp_dir.clone()];
    allow_read.extend(
        with_real_paths(&case.plugin_dirs)
            .into_iter()
            .filter(|dir| !deny_paths.iter().any(|denied| same_folded(denied, dir) || inside_folded(denied, dir))),
    );
    allow_read.extend(add_dirs.iter().cloned());
    allow_read.extend(readable_path_dirs.iter().cloned());
    allow_read.extend(ca_bundles.iter().cloned());
    let case_env: Vec<(String, String)> = case.execution.env.clone();
    let env_pairs: Vec<(String, String)> = env.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
    let mut deny_vars: Vec<String> = creds::credential_env_names(&env_pairs);
    deny_vars.extend(PROXY_VARS.iter().map(|s| s.to_string()));
    deny_vars.extend(creds::credential_env_vars(&env_pairs));
    let valid_name = regex::Regex::new(r"^[A-Za-z_][A-Za-z0-9_]*$").expect("valid");
    let mut env_denies: Vec<Value> = Vec::new();
    for name in dedup(deny_vars) {
        if case_env.iter().any(|(key, value)| *key == name && env.get(&name) == Some(value)) {
            continue;
        }
        if PROXY_PLACEHOLDERS.contains(&name.as_str()) && env.get(&name).map(String::as_str) == Some(PROXY_INJECTED) {
            continue;
        }
        if !valid_name.is_match(&name) {
            env.remove(&name);
            continue;
        }
        env_denies.push(json!({ "name": name, "mode": "deny" }));
    }
    let mut deny_write = settings_list(deny_write);
    let mut deny_read = settings_list(deny_read);
    let allow_read_values: Vec<String> = dedup(allow_read.iter().map(|path| settings_path(path)).collect::<Vec<String>>());
    let mut allow_read: Vec<Value> = allow_read_values.into_iter().map(Value::String).collect();
    let mut credential_files: Vec<String> = deny_files.iter().map(|path| settings_path(path)).collect();
    if matches!(platform(), "linux" | "wsl") {
        let strings = |values: &[Value]| values.iter().filter_map(Value::as_str).map(str::to_string).collect::<Vec<String>>();
        deny_write = real_settings_paths(strings(&deny_write)).into_iter().map(Value::String).collect();
        deny_read = real_settings_paths(strings(&deny_read)).into_iter().map(Value::String).collect();
        allow_read = real_settings_paths(strings(&allow_read)).into_iter().map(Value::String).collect();
        credential_files = real_settings_paths(credential_files);
    }
    let allow_write: Vec<String> = [&sandbox.home, &sandbox.tmp_dir].iter().map(|path| settings_path(path)).collect();
    let files: Vec<Value> = credential_files.iter().map(|path| json!({ "path": path, "mode": "deny" })).collect();
    let settings = json!({
        "sandbox": {
            "enabled": true,
            "failIfUnavailable": true,
            "autoAllowBashIfSandboxed": false,
            "allowUnsandboxedCommands": false,
            "filesystem": {
                "allowWrite": allow_write,
                "denyWrite": deny_write,
                "denyRead": deny_read,
                "allowRead": allow_read,
            },
            "network": { "allowedDomains": domains },
            "credentials": {
                "envVars": env_denies,
                "files": files,
            },
        }
    });
    let text = serde_json::to_string_pretty(&settings).unwrap_or_default();
    if text.len() > SANDBOX_SETTINGS_MAX {
        return Err(Refusal::new(
            "A shell tool was granted, but the run's sandbox settings are too large or not valid, so the run was refused rather than run unconfined. A very long list of files in ansible.cfg can cause this: shorten it, or drop the shell grant.",
            "eval shell grant refused: the sandbox settings would not load",
        ));
    }
    let path = sandbox.config_dir.join("settings.json");
    let mut file = fs::OpenOptions::new().write(true).create_new(true).open(&path).map_err(|error| Refusal::plain(error.to_string()).with_code(errno_code(&error)))?;
    use std::io::Write as _;
    file.write_all(text.as_bytes()).map_err(|error| Refusal::plain(error.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plugin_eval::case::{CaseSource, Context, Execution};

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("evalc-fence-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        crate::platform::canonicalize(&dir).unwrap()
    }

    fn strings(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| item.to_string()).collect()
    }

    pub(crate) fn case_at(dir: &Path, plugin: Option<&Path>) -> Case {
        Case {
            schema_version: "1".into(),
            name: "demo".into(),
            description: None,
            tags: Vec::new(),
            plugins: None,
            context: Context::default(),
            execution: Execution {
                prompt: "do it".into(),
                max_turns: 4,
                timeout_seconds: 60,
                model: None,
                allowed_tools: Vec::new(),
                disallowed_tools: None,
                artifact_publish: None,
                growthbook_overrides: None,
                append_system_prompt: None,
                env: Vec::new(),
            },
            runs: 1,
            graders: Vec::new(),
            expected_outcome: None,
            case_file: dir.join("case.yaml"),
            case_dir: dir.to_path_buf(),
            case_source: CaseSource::CaseYaml,
            plugin_dirs: plugin.map(|p| vec![p.to_path_buf()]).unwrap_or_default(),
            plugin_dirs_under_test: plugin.map(|p| vec![p.to_path_buf()]).unwrap_or_default(),
            eval_dir_segments: vec!["evals".into()],
        }
    }

    #[test]
    fn rule_lists_split_on_commas_and_spaces_outside_parentheses() {
        assert_eq!(split_rules(&strings(&["Read, Bash(git log:*) Grep", "", "Edit"])), strings(&["Read", "Bash(git log:*)", "Grep", "Edit"]));
    }

    #[test]
    fn operator_grants_refuse_never_tools_and_malformed_entries() {
        let grants = resolve_grants(&[], &strings(&["Bash", "Monitor", "Read(x"]), &GrantOptions::default());
        assert_eq!(grants.allowed, strings(&["Bash"]));
        assert_eq!(grants.denied, strings(&["Monitor", "Read(x"]));
    }

    #[test]
    fn case_grants_need_an_operator_grant_unless_ungated() {
        let case_allowed = strings(&["Read", "Bash", "WebFetch", "Edit(/etc/**)", "Edit(src/**)", "mcp__github__get_issue"]);
        let grants = resolve_grants(&case_allowed, &strings(&["Bash", "Edit", "mcp__github__*"]), &GrantOptions::default());
        assert_eq!(grants.allowed, strings(&["Bash", "Edit", "mcp__github__*", "Read"]));
        assert_eq!(grants.denied, strings(&["WebFetch", "Edit(/etc/**)"]));
        let withheld = resolve_grants(&strings(&["Bash"]), &strings(&["Bash"]), &GrantOptions { disallowed_tools: strings(&["Bash"]), ..Default::default() });
        assert!(withheld.allowed.is_empty());
    }

    #[test]
    fn artifact_publishing_grants_the_artifact_tools() {
        let grants = resolve_grants(&strings(&["Artifact"]), &[], &GrantOptions { artifact_publish_granted: true, ..Default::default() });
        assert!(grants.allowed.contains(&"Artifact".to_string()));
        assert!(grants.allowed.contains(&"mcp__claude-artifacts__publish_version".to_string()));
        assert!(grants.denied.is_empty());
    }

    #[test]
    fn disallow_lists_accept_only_bare_builtin_names() {
        let parsed = parse_disallowed(&strings(&["Agent, TaskStop", "Bash(rm:*)", "mcp__x__y", "Bash"]));
        assert_eq!(parsed.tools, strings(&["Agent", "TaskStop", "Bash"]));
        assert_eq!(parsed.rejected, strings(&["Bash(rm:*)", "mcp__x__y"]));
        assert_eq!(
            disallow_refusal(&strings(&["Bash(rm:*)"])),
            "\"Bash(rm:*)\" cannot be disallowed: it is not a built-in tool that this version of Claude Code can remove. Use bare names such as Agent or TaskStop; patterns such as Bash(rm:*) and MCP tools are not accepted."
        );
        assert!(disallow_refusal(&strings(&["a", "b"])).starts_with("\"a\", \"b\" cannot be disallowed: they are not built-in tools"));
    }

    #[test]
    fn withheld_tools_cover_ungranted_shells_and_never_tools() {
        let none = withheld_tools(&[], &[]);
        for name in ["Bash", "PowerShell", "Monitor", "EnterWorktree", "ExitWorktree", "Write", "WebFetch"] {
            assert!(none.contains(&name.to_string()), "{name} missing from {none:?}");
        }
        for name in ["Read", "Grep", "Skill", "ToolSearch", "EndConversation"] {
            assert!(!none.contains(&name.to_string()), "{name} withheld");
        }
        let shell = withheld_tools(&strings(&["Bash"]), &strings(&["Agent"]));
        assert!(!shell.contains(&"Bash".to_string()));
        assert!(!shell.contains(&"GetTask".to_string()));
        assert_eq!(shell.last(), Some(&"Agent".to_string()));
        let edit = withheld_tools(&strings(&["Edit"]), &[]);
        assert!(!edit.contains(&"Write".to_string()) && !edit.contains(&"NotebookEdit".to_string()));
    }

    #[test]
    fn file_rules_are_scoped_to_the_run_directories() {
        assert_eq!(rule_path(Path::new("/a/b")), "//a/b");
        let cwd = Path::new("/w/cwd");
        assert_eq!(
            anchor_relative_rules(&strings(&["Read(src/x.txt)", "Edit(./notes.md)", "Read(/etc/hosts)", "Bash(ls)"]), cwd),
            strings(&["Read(//w/cwd/src/x.txt)", "Edit(//w/cwd/**/notes.md)", "Read(/etc/hosts)", "Bash(ls)"])
        );
        assert_eq!(
            scope_read_grants(&strings(&["Read", "Bash"]), &[PathBuf::from("/h")], &[PathBuf::from("/p/f.md")]),
            strings(&["Bash", "Read(//h/**)", "Glob(//h/**)", "Grep(//h/**)", "Read(//p/f.md)"])
        );
        assert_eq!(
            scope_edit_grants(&strings(&["Write", "Read"]), &[PathBuf::from("/w")]),
            strings(&["Read", "Edit(//w/**)", "Write(//w/**)"])
        );
    }

    #[test]
    fn unscopable_path_segments_are_refused() {
        let error = require_rule_safe(Path::new("/tmp/a (copy)/b"), "plugin entry").unwrap_err();
        assert_eq!(error.telemetry.as_deref(), Some("eval path unsafe for permission rule"));
        assert!(error.message.starts_with("plugin entry directory name \"\"a (copy)\"\" contains a character"));
        let error = require_rule_safe(Path::new("/tmp/ab /c"), "sandbox").unwrap_err();
        assert_eq!(error.telemetry.as_deref(), Some("eval path segment has edge whitespace"));
        assert!(require_rule_safe(Path::new("/tmp/plain/dir"), "sandbox").is_ok());
    }

    #[test]
    fn case_paths_must_stay_inside_the_case() {
        let dir = scratch("paths");
        fs::write(dir.join("history.jsonl"), "{}\n").unwrap();
        let case = case_at(&dir, None);
        let error = case_path(&case, "../outside").unwrap_err();
        assert_eq!(error.message, "case \"demo\": path \"../outside\" escapes the case directory (`..` or an absolute path) \u{2014} it must name something inside it");
        let missing = case_path(&case, "nope").unwrap_err();
        assert_eq!(missing.code.as_deref(), Some("ENOENT"));
        assert_eq!(case_file(&case, "history.jsonl", "history_file").unwrap(), dir.join("history.jsonl"));
        #[cfg(unix)]
        {
            fs::hard_link(dir.join("history.jsonl"), dir.join("again.jsonl")).unwrap();
            let linked = case_file(&case, "history.jsonl", "history_file").unwrap_err();
            assert_eq!(linked.telemetry.as_deref(), Some("eval case file escapes suite via link"));
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn vcs_metadata_above_a_tree_is_found() {
        let dir = scratch("vcs");
        fs::create_dir_all(dir.join(".git").join("objects")).unwrap();
        fs::write(dir.join(".git").join("HEAD"), "ref: refs/heads/main\n").unwrap();
        fs::create_dir_all(dir.join("plugin")).unwrap();
        let found = vcs_dirs(&dir.join("plugin"), "case \"demo\"", &[], &mut |_| {}).unwrap();
        assert!(found.contains(&dir.join(".git")), "{found:?}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_read_fence_denies_the_suite_and_the_plugin_repository() {
        let dir = scratch("scope");
        let plugin = dir.join("plugin");
        let case_dir = plugin.join("evals").join("one");
        fs::create_dir_all(&case_dir).unwrap();
        fs::create_dir_all(plugin.join("skills")).unwrap();
        fs::write(plugin.join("README.md"), "hi").unwrap();
        fs::write(case_dir.join("case.yaml"), "name: one\n").unwrap();
        fs::create_dir_all(plugin.join(".git")).unwrap();
        let case = case_at(&case_dir, Some(&plugin));
        let scope = read_scope(&case, &[]).unwrap();
        let evals = rule_path(&plugin.join("evals"));
        assert!(scope.denies.contains(&format!("Read({evals})")), "{:?}", scope.denies);
        assert!(scope.denies.contains(&format!("Read({evals}/**)")));
        assert!(scope.deny_paths.contains(&plugin.join("evals")));
        assert!(scope.deny_paths.contains(&plugin.join(".git")), "{:?}", scope.deny_paths);
        assert!(!scope.deny_paths.contains(&plugin.join("skills")));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn add_dirs_may_only_name_fixtures_inside_the_case() {
        let dir = scratch("adddirs");
        let plugin = dir.join("plugin");
        let case_dir = plugin.join("evals").join("one");
        fs::create_dir_all(case_dir.join("fixtures")).unwrap();
        fs::create_dir_all(case_dir.join("graders")).unwrap();
        let mut case = case_at(&case_dir, Some(&plugin));
        case.context.add_dirs = vec!["graders".into()];
        let dirs = add_dirs(&case).unwrap();
        let error = read_scope(&case, &dirs).unwrap_err();
        assert_eq!(error.telemetry.as_deref(), Some("eval add_dir covers case definitions"));
        case.context.add_dirs = vec!["fixtures".into()];
        let dirs = add_dirs(&case).unwrap();
        let scope = read_scope(&case, &dirs).unwrap();
        assert!(!scope.deny_paths.iter().any(|path| path.starts_with(case_dir.join("fixtures"))), "{:?}", scope.deny_paths);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn wsl_mount_tables_name_the_windows_side() {
        let table = "C: /mnt/c 9p rw,aname=drvfs 0 0\nnone /proc proc rw 0 0\n//srv/share /mnt/s\\040x cifs rw 0 0\n";
        assert_eq!(windows_mounts(table), vec![PathBuf::from("/mnt/c"), PathBuf::from("/mnt/s x")]);
        let error = wsl_windows_mounts(Some("none /proc proc rw 0 0\n")).unwrap_err();
        assert_eq!(error.telemetry.as_deref(), Some("eval: WSL Windows-side mounts undetermined"));
    }

    #[test]
    fn managed_settings_that_weaken_the_sandbox_refuse_a_shell_grant() {
        let sandbox = |value: Value| vec![value.as_object().unwrap().clone()];
        assert_eq!(managed_sandbox_weakness(&sandbox(json!({ "enabled": false })), false).as_deref(), Some("sandbox.enabled is false"));
        assert_eq!(managed_sandbox_weakness(&sandbox(json!({ "network": { "allowManagedDomainsOnly": true } })), false), None);
        assert!(managed_sandbox_weakness(&sandbox(json!({ "network": { "allowManagedDomainsOnly": true } })), true).unwrap().starts_with("sandbox.network.allowManagedDomainsOnly"));
        assert_eq!(managed_sandbox_weakness(&sandbox(json!({ "enabled": true, "failIfUnavailable": true })), true), None);
    }

    #[test]
    fn no_shell_grant_writes_no_sandbox_settings() {
        let dir = scratch("noshell");
        let sandbox = Sandbox {
            root: dir.clone(),
            cwd: dir.join("home/cwd"),
            config_dir: dir.join("config"),
            home: dir.join("home"),
            out_dir: dir.join("out"),
            tmp_dir: dir.join("tmp"),
            operator_config_dir: dir.join("operator"),
        };
        fs::create_dir_all(&sandbox.config_dir).unwrap();
        let case = case_at(&dir, None);
        let mut env = std::collections::BTreeMap::new();
        write_shell_sandbox_settings(&sandbox, &strings(&["Read"]), &[], &case, &mut env, None, None).unwrap();
        assert!(!sandbox.config_dir.join("settings.json").exists());
        let _ = fs::remove_dir_all(&dir);
    }
}
