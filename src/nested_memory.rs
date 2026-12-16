use std::collections::HashSet;
use std::path::{Path, PathBuf};

use parking_lot::Mutex;
use serde_json::{json, Map, Value};

use crate::config::{MemoryFile, NestedFile};
use crate::tools::Runtime;

#[derive(Default)]
struct State {
    seen: HashSet<PathBuf>,
    pending: Vec<PathBuf>,
    agents_seen: HashSet<PathBuf>,
    agents_root: Option<PathBuf>,
    shown: std::collections::HashMap<PathBuf, String>,
}

pub(crate) struct Worktree {
    root: PathBuf,
    checkout: PathBuf,
}

fn within(path: &Path, base: &Path) -> bool {
    path.starts_with(base)
}

fn checkout_of(dir: &Path) -> Option<PathBuf> {
    let worktrees = dir.parent()?;
    let claude = worktrees.parent()?;
    (worktrees.file_name()? == "worktrees" && claude.file_name()? == ".claude").then(|| claude.parent().map(Path::to_path_buf)).flatten()
}

pub(crate) fn worktree_of(path: &Path, limit: &Path) -> Option<Worktree> {
    let mut found = None;
    for dir in path.ancestors() {
        if dir == limit || dir.parent().is_none() {
            break;
        }
        let Some(checkout) = checkout_of(dir) else { continue };
        if within(&checkout, limit) || (within(limit, &checkout) && !within(limit, &checkout.join(".claude").join("worktrees"))) {
            found = Some(Worktree { root: dir.to_path_buf(), checkout });
        }
    }
    found
}

impl Worktree {
    pub(crate) fn to_checkout(&self, path: &Path) -> PathBuf {
        match path.strip_prefix(&self.root) {
            Ok(rest) => self.checkout.join(rest),
            Err(_) => path.to_path_buf(),
        }
    }

    pub(crate) fn to_worktree(&self, path: &Path) -> PathBuf {
        match path.strip_prefix(&self.checkout) {
            Ok(rest) if path != self.checkout => self.root.join(rest),
            _ => path.to_path_buf(),
        }
    }
}

fn checkout_path(path: &Path) -> PathBuf {
    match worktree_of(path, Path::new("/")) {
        Some(worktree) => worktree.to_checkout(path),
        None => path.to_path_buf(),
    }
}

static STATE: std::sync::LazyLock<Mutex<std::collections::HashMap<usize, State>>> =
    std::sync::LazyLock::new(|| Mutex::new(std::collections::HashMap::new()));

pub fn key_of(rt: &Runtime) -> usize {
    rt as *const Runtime as usize
}

fn real(path: &Path) -> PathBuf {
    crate::config::real_path(path).unwrap_or_else(|| path.to_path_buf())
}

pub fn note_read(key: usize, path: &Path) {
    if crate::config::bare_session() {
        return;
    }
    let mut states = STATE.lock();
    let state = states.entry(key).or_default();
    if !state.pending.iter().any(|known| known == path) {
        state.pending.push(path.to_path_buf());
    }
}

pub fn snapshot(rt: &Runtime) -> Vec<PathBuf> {
    STATE.lock().get(&key_of(rt)).map(|state| state.pending.clone()).unwrap_or_default()
}

pub fn restore(rt: &Runtime, pending: Vec<PathBuf>) {
    STATE.lock().entry(key_of(rt)).or_default().pending = pending;
}

pub fn reset() {
    STATE.lock().clear();
}

pub struct Owed {
    pub attachment: Value,
    pub rendered: String,
    pub display_path: String,
    pub content: String,
    file: MemoryFile,
    globs: Option<Vec<String>>,
    trigger: PathBuf,
}

impl Owed {
    pub fn report(&self, rt: &Runtime) {
        crate::instructions_loaded::report_nested(rt, &self.file, self.globs.as_deref(), &self.trigger);
    }
}

fn display_path(path: &Path, cwd: &Path) -> String {
    path.strip_prefix(cwd).unwrap_or(path).to_string_lossy().into_owned()
}

const CUT_NOTE: &str = "\n\n> Only the start of this file is shown.";

fn cut_limit(model: &str) -> usize {
    let window = crate::config::context_window(model) as f64;
    let by_window = (window * 0.05 * crate::compact::trigger_bytes_per_token(model) as f64).round() as usize;
    by_window.max(40_000)
}

fn cut_to_limit(content: &str, path: &Path, limit: usize) -> Option<String> {
    let trimmed = content.trim();
    let units: Vec<u16> = trimmed.encode_utf16().collect();
    if units.len() <= limit {
        return None;
    }
    let window = String::from_utf16_lossy(&units[..(limit + 1).min(units.len())]);
    let newline = window.rfind('\n').filter(|at| *at > 0).map(|at| window[..at].encode_utf16().count());
    let end = newline.unwrap_or(limit);
    let mut end = end;
    if end > 0 && (0xD800..0xDC00).contains(&units[end - 1]) {
        end -= 1;
    }
    let head = String::from_utf16_lossy(&units[..end]);
    let from = if newline.is_some() { head.matches('\n').count() + 2 } else { 1 };
    Some(format!("{head}{CUT_NOTE} For the rest, call Read on {} with offset={from} and a limit.", path.display()))
}

fn attachment_of(nested: &NestedFile, cwd: &Path, cut: bool, replaces: Option<&Path>) -> Value {
    let mut content = Map::new();
    content.insert("path".into(), json!(nested.file.path));
    content.insert("type".into(), json!(nested.file.kind.as_str()));
    content.insert("content".into(), json!(nested.content));
    if let Some(globs) = &nested.globs {
        content.insert("globs".into(), json!(globs));
    }
    content.insert("contentDiffersFromDisk".into(), json!(nested.differs));
    if nested.differs && !cut {
        content.insert("rawContent".into(), json!(nested.raw));
    }
    if let Some(parent) = &nested.file.parent {
        content.insert("parent".into(), json!(parent));
    }
    if nested.is_rule {
        content.insert("isRule".into(), json!(true));
    }
    let mut attachment = json!({
        "type": "nested_memory",
        "path": nested.file.path,
        "content": Value::Object(content),
        "displayPath": display_path(&nested.file.path, cwd),
    });
    if let Some(path) = replaces {
        attachment["replacesPath"] = json!(path);
    }
    attachment
}

type Tap = fn(display_path: &str, content: &str);

static TAPS: std::sync::LazyLock<Mutex<Vec<Tap>>> = std::sync::LazyLock::new(|| Mutex::new(Vec::new()));

pub fn register_tap(tap: Tap) {
    TAPS.lock().push(tap);
}

pub fn notify_attached(owed: &[Owed]) {
    let taps = TAPS.lock().clone();
    for item in owed {
        for tap in &taps {
            tap(&item.display_path, &item.content);
        }
    }
}

/// The instruction files the reads since the last call bring in. The real
/// paths looked up are remembered for this call only.
pub fn take(rt: &Runtime) -> Vec<Owed> {
    crate::config::real_paths_held(|| take_held(rt))
}

fn take_held(rt: &Runtime) -> Vec<Owed> {
    let key = key_of(rt);
    let mut pending = STATE.lock().get_mut(&key).map(|state| std::mem::take(&mut state.pending)).unwrap_or_default();
    let root = rt.policy.lock().unwrap_or_else(|error| error.into_inner()).root.clone();
    let start_trigger = (rt.depth == 0)
        .then(|| crate::session::start_folder::instructions_trigger(&root))
        .flatten()
        .filter(|trigger| !pending.contains(trigger));
    if let Some(trigger) = &start_trigger {
        pending.insert(0, trigger.clone());
    }
    if pending.is_empty() {
        return Vec::new();
    }
    let cwd = crate::session::start_folder::as_root(&rt.cwd(), &root);
    let limit = cut_limit(&rt.model.lock().unwrap_or_else(|error| error.into_inner()));
    let mut seen = STATE.lock().get_mut(&key).map(|state| std::mem::take(&mut state.seen)).unwrap_or_default();
    let mut shown = STATE.lock().get_mut(&key).map(|state| std::mem::take(&mut state.shown)).unwrap_or_default();
    // What the session announced when it started counts as shown.
    for file in crate::config::collect_memory(&cwd, rt.bare) {
        seen.insert(real(&file.path));
        shown.entry(file.path).or_insert_with(|| file.text.trim().to_string());
    }
    let mut rule_reads = crate::config::RuleReads::new();
    let mut owed = Vec::new();
    let mut withheld = Vec::new();
    let withhold = |path: &Path| withhold_reason(&rt.policy.lock().unwrap_or_else(|error| error.into_inner()), &cwd, path);
    for touched in pending {
        // The model's own read is the file's read state.
        if start_trigger.as_ref() != Some(&touched) {
            seen.insert(real(&touched));
        }
        for mut nested in crate::config::nested_candidates(&touched, &cwd, &mut seen, &mut rule_reads) {
            if let Some(why) = withhold(&nested.file.path) {
                withheld.push((nested.file.path.clone(), why));
                continue;
            }
            let text = nested.content.trim().to_string();
            let twin = checkout_path(&nested.file.path);
            let replaces = !shown.contains_key(&nested.file.path) && shown.contains_key(&twin);
            if replaces && shown.get(&twin).is_some_and(|held| *held == text) {
                continue;
            }
            let mut cut = false;
            if nested.file.kind != crate::config::MemoryKind::Managed {
                if let Some(shortened) = cut_to_limit(&nested.content, &nested.file.path, limit) {
                    nested.content = shortened;
                    cut = true;
                    if crate::config::growthbook_feature("tengu_quizzical_mango") != Some(serde_json::Value::Bool(false)) {
                        crate::tools::files::mark_start_only(rt, &nested.file.path);
                    }
                }
            }
            shown.insert(nested.file.path.clone(), if cut { nested.content.clone() } else { text });
            let replaces = replaces.then_some(twin);
            let heading = match &replaces {
                Some(twin) => format!("Contents of {} (in its worktree it replaces {}):", nested.file.path.display(), twin.display()),
                None => format!("Contents of {}:", nested.file.path.display()),
            };
            let rendered = crate::memory_text::defang_tags(&format!("{heading}\n\n{}", nested.content));
            owed.push(Owed {
                attachment: attachment_of(&nested, &cwd, cut, replaces.as_deref()),
                display_path: display_path(&nested.file.path, &cwd),
                content: nested.content.clone(),
                rendered,
                globs: nested.globs.clone(),
                trigger: touched.clone(),
                file: nested.file,
            });
        }
    }
    {
        let mut states = STATE.lock();
        let state = states.entry(key).or_default();
        state.seen = seen;
        state.shown = shown;
    }
    if !withheld.is_empty() {
        WITHHELD.lock().withhold(withheld, rt.depth == 0, crate::builtin_agents::print_mode());
    }
    owed
}

const WITHHELD_CAP: usize = 200;

fn why_text(why: &str) -> &'static str {
    match why {
        "denied" => "a Read deny rule covers it",
        "outside" => "it's read from outside your working directories, where reads are blocked",
        "unjudged" => "a Read deny rule couldn't be checked without a working directory",
        _ => "where it leads couldn't be worked out",
    }
}

fn withhold_reason(policy: &crate::permissions::PermissionPolicy, cwd: &Path, path: &Path) -> Option<&'static str> {
    let resolved = match crate::platform::canonicalize(path) {
        Ok(resolved) => resolved,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => path.to_path_buf(),
        Err(_) => return Some("unsettled"),
    };
    let denied = |path: &Path| matches!(
        policy.rule_floor(cwd, "Read", &json!({"file_path": path.to_string_lossy()})),
        Some(crate::permissions::Decision::Deny),
    );
    (denied(path) || (resolved != path && denied(&resolved))).then_some("denied")
}

struct WithheldFiles {
    token: String,
    logged: HashSet<PathBuf>,
    owed: Vec<(PathBuf, &'static str)>,
    announced: HashSet<PathBuf>,
    fresh: Vec<(PathBuf, &'static str)>,
}

static WITHHELD: std::sync::LazyLock<Mutex<WithheldFiles>> = std::sync::LazyLock::new(|| Mutex::new(WithheldFiles::new()));

impl WithheldFiles {
    fn new() -> Self {
        WithheldFiles {
            token: uuid::Uuid::new_v4().to_string(),
            logged: HashSet::new(),
            owed: Vec::new(),
            announced: HashSet::new(),
            fresh: Vec::new(),
        }
    }

    fn withhold(&mut self, entries: Vec<(PathBuf, &'static str)>, main: bool, print: bool) {
        self.log(&entries);
        for entry in entries {
            let listed = |list: &[(PathBuf, &str)]| list.iter().any(|(path, _)| *path == entry.0);
            if main {
                if !self.announced.contains(&entry.0) && !listed(&self.owed) && !listed(&self.fresh) && self.fresh.len() < WITHHELD_CAP {
                    self.fresh.push(entry);
                }
            } else if !print && !listed(&self.owed) && self.owed.len() < WITHHELD_CAP {
                self.owed.push(entry);
            }
        }
    }

    fn announce(&mut self, loaded: &[PathBuf], cwd: &Path, print: bool) -> Option<Value> {
        let mut entries = std::mem::take(&mut self.fresh);
        entries.extend(std::mem::take(&mut self.owed).into_iter().filter(|(path, _)| !self.announced.contains(path)));
        entries.retain(|(path, _)| !loaded.contains(path));
        if entries.is_empty() || print {
            return None;
        }
        for (path, _) in &entries {
            if self.announced.len() < WITHHELD_CAP {
                self.announced.insert(path.clone());
            }
        }
        let entries: Vec<Value> = entries.iter()
            .map(|(path, why)| json!({"path": path, "why": why, "displayPath": display_path(path, cwd)}))
            .collect();
        Some(json!({"type": "withheld_memory", "entries": entries, "by": self.token}))
    }

    fn log(&mut self, entries: &[(PathBuf, &'static str)]) {
        for (path, why) in entries {
            if self.logged.len() < WITHHELD_CAP && self.logged.insert(path.clone()) {
                crate::skills::debug_log_line(&format!("Instruction file not loaded: {} ({})", path.display(), why_text(why)));
            }
        }
    }
}

static JUDGE: std::sync::LazyLock<Mutex<Option<std::sync::Arc<std::sync::Mutex<crate::permissions::PermissionPolicy>>>>> =
    std::sync::LazyLock::new(|| Mutex::new(None));

#[derive(Default)]
struct StartupHold {
    root: PathBuf,
    verdicts: std::collections::HashMap<PathBuf, Option<&'static str>>,
    withheld: Vec<(PathBuf, &'static str)>,
}

static STARTUP: std::sync::LazyLock<Mutex<StartupHold>> = std::sync::LazyLock::new(|| Mutex::new(StartupHold::default()));

pub fn judge_with(policy: std::sync::Arc<std::sync::Mutex<crate::permissions::PermissionPolicy>>) {
    *JUDGE.lock() = Some(policy);
}

pub fn hold_startup(cwd: &Path, files: Vec<MemoryFile>) -> Vec<MemoryFile> {
    let Some(judge) = JUDGE.lock().clone() else { return files };
    let mut startup = STARTUP.lock();
    if startup.root != cwd {
        startup.verdicts.clear();
    }
    let policy = judge.try_lock().ok();
    let mut dropped: HashSet<PathBuf> = HashSet::new();
    let mut withheld: Vec<(PathBuf, &'static str)> = Vec::new();
    let mut kept = Vec::with_capacity(files.len());
    for file in files {
        if file.parent.as_ref().is_some_and(|parent| dropped.contains(parent)) {
            dropped.insert(file.path);
            continue;
        }
        if !matches!(file.kind, crate::config::MemoryKind::Project | crate::config::MemoryKind::Local) {
            kept.push(file);
            continue;
        }
        let verdict = match policy.as_deref() {
            Some(policy) => {
                let verdict = withhold_reason(policy, cwd, &file.path);
                startup.verdicts.insert(file.path.clone(), verdict);
                verdict
            }
            None => startup.verdicts.get(&file.path).copied().flatten(),
        };
        match verdict {
            Some(why) => {
                if withheld.len() < WITHHELD_CAP && !withheld.iter().any(|(path, _)| *path == file.path) {
                    withheld.push((file.path.clone(), why));
                }
                dropped.insert(file.path);
            }
            None => kept.push(file),
        }
    }
    drop(policy);
    WITHHELD.lock().log(&withheld);
    startup.root = cwd.to_path_buf();
    startup.withheld = withheld;
    kept
}

pub fn startup_withheld(cwd: &Path) -> Vec<(PathBuf, &'static str)> {
    let startup = STARTUP.lock();
    if startup.root != cwd { Vec::new() } else { startup.withheld.clone() }
}

const NOTICE_SHOWN: usize = 20;

pub struct WithheldRow {
    pub lead: String,
    pub mark: &'static str,
    pub path: String,
}

pub fn withheld_notice(entries: &[(PathBuf, &'static str)], cwd: &Path) -> (Vec<WithheldRow>, Option<String>) {
    let rows = entries.iter().take(NOTICE_SHOWN).map(|(path, why)| {
        let shown = match path.strip_prefix(cwd) {
            Ok(rest) if !rest.as_os_str().is_empty() => rest.display().to_string(),
            _ => path.display().to_string(),
        };
        let collapsed = shown.split_whitespace().collect::<Vec<_>>().join(" ");
        WithheldRow { lead: format!("Instruction file not loaded ({}):", why_text(why)), mark: "path:", path: collapsed }
    }).collect();
    let more = entries.len().saturating_sub(NOTICE_SHOWN);
    let tail = (more > 0).then(|| format!("and {more} more instruction {} not loaded", if more == 1 { "file" } else { "files" }));
    (rows, tail)
}

pub fn withheld_notice_active(cwd: &Path) -> Option<Vec<(PathBuf, &'static str)>> {
    if crate::config::safe_mode() || crate::env_registry::env_bool("CLAUDE_CODE_DISABLE_CLAUDE_MDS") {
        return None;
    }
    Some(startup_withheld(cwd)).filter(|entries| !entries.is_empty())
}

pub(crate) fn startup_announcement(cwd: &Path) -> Option<Value> {
    let entries = withheld_notice_active(cwd)?;
    let mut files = WITHHELD.lock();
    files.withhold(entries, true, false);
    files.announce(&[], cwd, false)
}

pub fn take_withheld(rt: &Runtime, loaded: &[Owed]) -> Option<Value> {
    if rt.depth != 0 {
        return None;
    }
    let loaded: Vec<PathBuf> = loaded.iter().map(|item| item.file.path.clone()).collect();
    WITHHELD.lock().announce(&loaded, &rt.cwd(), crate::builtin_agents::print_mode())
}

fn speaks(path: &Path) -> Option<String> {
    let meta = std::fs::metadata(path).ok().filter(|meta| meta.is_file() && meta.len() <= 4_194_304)?;
    let _ = meta;
    std::fs::read_to_string(path).ok().filter(|text| !text.trim().is_empty())
}

const CLAUDE_NAMES: [&str; 3] = ["CLAUDE.md", ".claude/CLAUDE.md", "CLAUDE.local.md"];

/// The AGENTS.md files a loop was given below `root`. A move to another
/// folder starts the record over, so the folders below the new one are
/// given again.
fn agents_given<'a>(state: &'a mut State, root: &Path) -> &'a mut HashSet<PathBuf> {
    if state.agents_root.as_deref() != Some(root) {
        state.agents_root = Some(root.to_path_buf());
        state.agents_seen.clear();
    }
    &mut state.agents_seen
}

pub fn agents_md_context(rt: &Runtime, input: &Value, tool_use_id: &str) -> Option<crate::hooks::HookAttachment> {
    if rt.bare
        || crate::config::safe_mode()
        || !crate::config::setting_source_enabled("projectSettings")
        || crate::env_registry::env_bool("CLAUDE_CODE_DISABLE_CLAUDE_MDS")
        || crate::env_registry::env_bool("CLAUDE_CODE_DISABLE_ATTACHMENTS")
    {
        return None;
    }
    let fallback = match crate::config::agents_md_mode()? {
        "claude-md-or-agents-md" => true,
        "claude-md-and-agents-md" => false,
        _ => return None,
    };
    let raw = input.get("file_path").and_then(Value::as_str)?;
    let file = rt.resolve_path(raw);
    let whole = input.get("offset").is_none() && input.get("limit").is_none();
    let cwd = rt.cwd();
    let user_memory = crate::config::config_dir().join("CLAUDE.md");
    let held = |path: &Path| withhold_reason(&rt.policy.lock().unwrap_or_else(|error| error.into_inner()), &cwd, path).is_some();
    let in_context = || crate::config::collect_memory(&cwd, rt.bare);
    // Held through the walk: parallel reads in one folder give its AGENTS.md once.
    let mut states = STATE.lock();
    let given = agents_given(states.entry(key_of(rt)).or_default(), &cwd);
    let files = agents_md_on_read(fallback, &cwd, &file, whole, &user_memory, given, &held, &in_context);
    drop(states);
    if files.is_empty() {
        return None;
    }
    // Each file given reaches the InstructionsLoaded hooks as a CLAUDE.md in
    // the same folder would.
    for loaded in &files {
        crate::instructions_loaded::report_nested(rt, loaded, None, &file);
    }
    let texts: Vec<String> = files.iter().map(|loaded| format!("Contents of {}:\n\n{}", loaded.path.display(), loaded.text)).collect();
    let rendered = format!("tool.call hook additional context: {}", texts.join("\n"));
    Some(crate::hooks::HookAttachment {
        attachment: json!({
            "type": "hook_additional_context",
            "content": texts,
            "hookName": "tool.call",
            "toolUseID": format!("{tool_use_id}-context"),
            "hookEvent": "PostToolUse",
        }),
        rendered: Some(rendered),
    })
}

/// The AGENTS.md files (and their imports) a read of `file` brings in: those
/// in the folders between `cwd` and the file, read as CLAUDE.md files are
/// (excludes, Read deny rules, imports), less what the context already holds
/// by path or text and what this loop was given. In fallback mode a project
/// with a CLAUDE.md, and any folder with one of its own, gets none.
#[allow(clippy::too_many_arguments)]
fn agents_md_on_read(
    fallback: bool,
    cwd: &Path,
    file: &Path,
    whole: bool,
    user_memory: &Path,
    given: &mut HashSet<PathBuf>,
    held: &dyn Fn(&Path) -> bool,
    in_context: &dyn Fn() -> Vec<MemoryFile>,
) -> Vec<MemoryFile> {
    let speaking = |dir: &Path| {
        let dir = crate::config::configuration_path(dir);
        CLAUDE_NAMES.iter().map(|name| dir.join(name)).any(|path| path != user_memory && speaks(&path).is_some())
    };
    if fallback && cwd.ancestors().filter(|dir| dir.parent().is_some()).any(speaking) {
        return Vec::new();
    }
    let mut dirs = Vec::new();
    let mut dir = file.parent().map(Path::to_path_buf);
    while let Some(current) = dir {
        if current == cwd || !current.starts_with(cwd) {
            break;
        }
        dir = current.parent().map(Path::to_path_buf);
        if !crate::sandbox::automount::is_automount_root(&current) {
            dirs.push(crate::config::configuration_path(&current).into_owned());
        }
    }
    if dirs.is_empty() {
        return Vec::new();
    }
    dirs.reverse();
    let kinds = [crate::config::MemoryKind::Project, crate::config::MemoryKind::Project, crate::config::MemoryKind::Local];
    let mut claude_reader = crate::config::InstructionReader::new(cwd);
    let mut agents_reader = crate::config::InstructionReader::new(cwd);
    let mut claude = Vec::new();
    let mut agents = Vec::new();
    for dir in &dirs {
        let mut own = false;
        for (name, kind) in CLAUDE_NAMES.iter().zip(kinds) {
            let path = dir.join(name);
            if path == user_memory {
                continue;
            }
            let read = claude_reader.read(&path, kind);
            own |= !read.is_empty();
            claude.extend(read);
        }
        if fallback && own {
            continue;
        }
        for name in ["AGENTS.md", ".claude/AGENTS.md"] {
            agents.extend(agents_reader.read(&dir.join(name), crate::config::MemoryKind::Project));
        }
    }
    // A held file keeps its imports out with it.
    let mut dropped: HashSet<PathBuf> = HashSet::new();
    agents.retain(|loaded| {
        let out = loaded.parent.as_ref().is_some_and(|parent| dropped.contains(parent)) || held(&loaded.path);
        if out {
            dropped.insert(loaded.path.clone());
        }
        !out
    });
    if agents.is_empty() {
        return Vec::new();
    }
    let context = in_context();
    let mut paths: HashSet<PathBuf> = context.iter().chain(&claude).map(|known| known.path.clone()).collect();
    let texts: HashSet<&str> = context
        .iter()
        .chain(&claude)
        .filter(|known| matches!(known.kind, crate::config::MemoryKind::Project | crate::config::MemoryKind::Local))
        .map(|known| known.text.trim())
        .collect();
    let mut out = Vec::new();
    for loaded in agents {
        let text = loaded.text.trim();
        if !paths.insert(loaded.path.clone()) || (!text.is_empty() && texts.contains(text)) {
            continue;
        }
        let key = real(&loaded.path);
        if given.contains(&key) {
            continue;
        }
        if loaded.path == file {
            if whole {
                given.insert(key);
            }
            continue;
        }
        given.insert(key);
        out.push(loaded);
    }
    out
}

#[cfg(test)]
mod agents_md_tests {
    use super::*;

    const NONE: &str = "/nonexistent/CLAUDE.md";

    fn temp_root(tag: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!("agents-md-{tag}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(root.join("sub")).unwrap();
        crate::platform::canonicalize(&root).unwrap()
    }

    fn read(fallback: bool, root: &Path, file: &Path, given: &mut HashSet<PathBuf>, held: &dyn Fn(&Path) -> bool, context: Vec<MemoryFile>) -> Vec<(PathBuf, String, Option<PathBuf>)> {
        agents_md_on_read(fallback, root, file, true, Path::new(NONE), given, held, &|| context.clone())
            .into_iter()
            .map(|loaded| (loaded.path, loaded.text, loaded.parent))
            .collect()
    }

    #[test]
    fn or_mode_skips_claude_md_folders_and_and_mode_does_not() {
        let root = temp_root("modes");
        let sub = root.join("sub");
        std::fs::write(sub.join("AGENTS.md"), "agents notes").unwrap();
        std::fs::write(sub.join("CLAUDE.md"), "claude notes").unwrap();
        let file = sub.join("main.rs");
        let open = |_: &Path| false;
        let mut given = HashSet::new();
        assert!(read(true, &root, &file, &mut given, &open, Vec::new()).is_empty());
        let and = read(false, &root, &file, &mut given, &open, Vec::new());
        assert_eq!(and, [(sub.join("AGENTS.md"), "agents notes".to_string(), None)]);
        assert!(read(false, &root, &file, &mut given, &open, Vec::new()).is_empty(), "given once per loop");
        std::fs::remove_file(sub.join("CLAUDE.md")).unwrap();
        std::fs::write(root.join("CLAUDE.md"), "root notes").unwrap();
        assert!(read(true, &root, &file, &mut HashSet::new(), &open, Vec::new()).is_empty());
        std::fs::remove_file(root.join("CLAUDE.md")).unwrap();
        assert!(read(true, &root, &sub.join("AGENTS.md"), &mut HashSet::new(), &open, Vec::new()).is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_subfolder_agents_md_is_read_as_claude_md_is_and_a_denied_one_stays_out() {
        let root = temp_root("read");
        let sub = root.join("sub");
        let deep = sub.join("deep");
        std::fs::create_dir_all(&deep).unwrap();
        std::fs::write(sub.join("AGENTS.md"), "---\ndescription: x\n---\nsub notes @notes.md").unwrap();
        std::fs::write(sub.join("notes.md"), "imported notes").unwrap();
        std::fs::write(deep.join("AGENTS.md"), "secret notes @../shared.md").unwrap();
        std::fs::write(sub.join("shared.md"), "imported only by the denied file").unwrap();
        let denied = deep.clone();
        let held = move |path: &Path| path.starts_with(&denied);
        let got = read(true, &root, &deep.join("main.rs"), &mut HashSet::new(), &held, Vec::new());
        let _ = std::fs::remove_dir_all(&root);
        assert_eq!(got, [
            (sub.join("AGENTS.md"), "sub notes @notes.md".to_string(), None),
            (sub.join("notes.md"), "imported notes".to_string(), Some(sub.join("AGENTS.md"))),
        ]);
    }

    #[test]
    fn an_agents_md_the_context_already_holds_is_not_given_again() {
        let root = temp_root("context");
        let sub = root.join("sub");
        let other = root.join("other");
        std::fs::create_dir_all(&other).unwrap();
        std::fs::write(sub.join("AGENTS.md"), "imported by CLAUDE.md").unwrap();
        std::fs::write(other.join("AGENTS.md"), "same as the root file").unwrap();
        let in_context = vec![
            MemoryFile { path: root.join("CLAUDE.md"), text: "same as the root file".into(), kind: crate::config::MemoryKind::Project, parent: None },
            MemoryFile { path: sub.join("AGENTS.md"), text: "imported by CLAUDE.md".into(), kind: crate::config::MemoryKind::Project, parent: Some(root.join("CLAUDE.md")) },
        ];
        let open = |_: &Path| false;
        let by_path = read(false, &root, &sub.join("main.rs"), &mut HashSet::new(), &open, in_context.clone());
        let by_text = read(false, &root, &other.join("main.rs"), &mut HashSet::new(), &open, in_context);
        let _ = std::fs::remove_dir_all(&root);
        assert!(by_path.is_empty());
        assert!(by_text.is_empty());
    }

    #[test]
    fn moving_to_another_folder_starts_the_given_record_over() {
        let mut state = State::default();
        agents_given(&mut state, Path::new("/a")).insert(PathBuf::from("/a/sub/AGENTS.md"));
        assert!(agents_given(&mut state, Path::new("/a")).contains(Path::new("/a/sub/AGENTS.md")));
        assert!(agents_given(&mut state, Path::new("/a/sub")).is_empty());
        assert!(agents_given(&mut state, Path::new("/a")).is_empty());
    }
}

#[cfg(test)]
mod worktree_tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn a_moved_link_resolves_anew_on_the_next_take() {
        let root = crate::platform::canonicalize(std::env::temp_dir()).unwrap().join(format!("real-held-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(root.join("a")).unwrap();
        std::fs::create_dir_all(root.join("b")).unwrap();
        let link = root.join("link");
        std::os::unix::fs::symlink(root.join("a"), &link).unwrap();
        crate::config::real_paths_held(|| {
            assert_eq!(real(&link), root.join("a"));
            std::fs::remove_file(&link).unwrap();
            std::os::unix::fs::symlink(root.join("b"), &link).unwrap();
            // One pass resolves a path once.
            assert_eq!(real(&link), root.join("a"));
        });
        assert_eq!(real(&link), root.join("b"));
        crate::config::real_paths_held(|| assert_eq!(real(&link), root.join("b")));
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_file_in_a_claude_worktree_maps_to_its_checkout_and_back() {
        let path = Path::new("/r/.claude/worktrees/wt/a/CLAUDE.md");
        assert_eq!(checkout_path(path), Path::new("/r/a/CLAUDE.md"));
        let worktree = worktree_of(Path::new("/r/.claude/worktrees/wt/a"), Path::new("/r")).unwrap();
        assert_eq!(worktree.to_checkout(Path::new("/r/.claude/worktrees/wt/a")), Path::new("/r/a"));
        assert_eq!(worktree.to_worktree(Path::new("/r/a")), Path::new("/r/.claude/worktrees/wt/a"));
        assert_eq!(worktree.to_worktree(Path::new("/r")), Path::new("/r"));
        assert_eq!(worktree.to_worktree(Path::new("/elsewhere/a")), Path::new("/elsewhere/a"));
    }

    #[test]
    fn only_folders_under_claude_worktrees_are_worktrees() {
        assert_eq!(checkout_path(Path::new("/r/wt/a/CLAUDE.md")), Path::new("/r/wt/a/CLAUDE.md"));
        assert_eq!(checkout_path(Path::new("/r/worktrees/wt/a")), Path::new("/r/worktrees/wt/a"));
    }

    #[test]
    fn a_session_inside_the_worktree_does_not_map_it() {
        assert!(worktree_of(Path::new("/r/.claude/worktrees/wt/a"), Path::new("/r/.claude/worktrees/wt")).is_none());
        assert!(worktree_of(Path::new("/r/sub/.claude/worktrees/wt/a"), Path::new("/r/sub")).is_some());
        assert!(worktree_of(Path::new("/r/.claude/worktrees/wt/x/.claude/worktrees/in/a"), Path::new("/r/.claude/worktrees/wt/x")).is_some());
    }
}

#[cfg(test)]
mod withheld_tests {
    use super::*;
    use crate::permissions::{Mode, PermissionPolicy};

    #[test]
    fn a_read_denied_instruction_file_is_held_back_and_announced_once() {
        let cwd = std::env::temp_dir().join(format!("withheld-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(cwd.join("secret")).unwrap();
        let cwd = crate::platform::canonicalize(&cwd).unwrap();
        std::fs::write(cwd.join("secret/CLAUDE.md"), "hidden").unwrap();
        std::fs::write(cwd.join("CLAUDE.md"), "shown").unwrap();
        let policy = PermissionPolicy::new(Mode::Default, &[], &["Read(./secret/**)".into()], &[], cwd.clone(), vec![], true);
        let denied = withhold_reason(&policy, &cwd, &cwd.join("secret/CLAUDE.md"));
        let open = withhold_reason(&policy, &cwd, &cwd.join("CLAUDE.md"));
        std::fs::remove_dir_all(&cwd).unwrap();
        assert_eq!((denied, open), (Some("denied"), None));

        let mut files = WithheldFiles::new();
        files.withhold(vec![(cwd.join("secret/CLAUDE.md"), "denied")], true, false);
        files.withhold(vec![(cwd.join("sub/CLAUDE.md"), "denied")], false, false);
        let attachment = files.announce(&[], &cwd, false).unwrap();
        assert_eq!(attachment, json!({
            "type": "withheld_memory",
            "entries": [
                {"path": cwd.join("secret/CLAUDE.md"), "why": "denied", "displayPath": "secret/CLAUDE.md"},
                {"path": cwd.join("sub/CLAUDE.md"), "why": "denied", "displayPath": "sub/CLAUDE.md"},
            ],
            "by": files.token,
        }));
        files.withhold(vec![(cwd.join("secret/CLAUDE.md"), "denied")], true, false);
        assert_eq!(files.announce(&[], &cwd, false), None);
        files.withhold(vec![(cwd.join("print/CLAUDE.md"), "denied")], true, true);
        assert_eq!(files.announce(&[], &cwd, true), None);
    }
}

#[cfg(test)]
mod startup_hold_tests {
    use super::*;
    use crate::config::MemoryKind;
    use crate::permissions::{Mode, PermissionPolicy};

    #[test]
    fn a_read_denied_startup_file_and_its_includes_are_held_back() {
        let cwd = std::env::temp_dir().join(format!("startup-held-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(cwd.join("secret")).unwrap();
        let cwd = crate::platform::canonicalize(&cwd).unwrap();
        let policy = PermissionPolicy::new(Mode::Default, &[], &["Read(./secret/**)".into()], &[], cwd.clone(), vec![], true);
        judge_with(std::sync::Arc::new(std::sync::Mutex::new(policy)));
        let file = |path: PathBuf, kind, parent: Option<PathBuf>| MemoryFile { path, text: "x".into(), kind, parent };
        let held = cwd.join("secret").join("CLAUDE.md");
        let files = vec![
            file(PathBuf::from("/managed/CLAUDE.md"), MemoryKind::Managed, None),
            file(cwd.join("CLAUDE.md"), MemoryKind::Project, None),
            file(held.clone(), MemoryKind::Project, None),
            file(cwd.join("notes.md"), MemoryKind::Project, Some(held.clone())),
            file(cwd.join("CLAUDE.local.md"), MemoryKind::Local, None),
        ];
        let kept: Vec<PathBuf> = hold_startup(&cwd, files).into_iter().map(|file| file.path).collect();
        let withheld = startup_withheld(&cwd);
        let announcement = startup_announcement(&cwd).unwrap();
        assert_eq!(announcement["entries"][0]["path"], json!(held));
        assert_eq!(announcement["entries"][0]["why"], "denied");
        assert!(startup_announcement(&cwd).is_none());
        let (rows, more) = withheld_notice(&withheld, &cwd);
        std::fs::remove_dir_all(&cwd).unwrap();
        assert_eq!(kept, vec![PathBuf::from("/managed/CLAUDE.md"), cwd.join("CLAUDE.md"), cwd.join("CLAUDE.local.md")]);
        assert_eq!(withheld, vec![(held, "denied")]);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].lead, "Instruction file not loaded (a Read deny rule covers it):");
        let shown = format!("secret{}CLAUDE.md", std::path::MAIN_SEPARATOR);
        assert_eq!((rows[0].mark, rows[0].path.as_str()), ("path:", shown.as_str()));
        assert_eq!(more, None);
        let many: Vec<(PathBuf, &'static str)> = (0..22).map(|n| (cwd.join(format!("d{n}/CLAUDE.md")), "denied")).collect();
        assert_eq!(withheld_notice(&many, &cwd).1.as_deref(), Some("and 2 more instruction files not loaded"));
    }
}
