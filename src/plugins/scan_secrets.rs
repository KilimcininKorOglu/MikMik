use std::cmp::Ordering;
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Component, Path, PathBuf};
use std::sync::{LazyLock, Mutex};

use serde_json::{json, Value};

const PLUGIN: &str = "plugin-authoring";
pub(crate) const TOOL: &str = "mcp__plugin-authoring__scan_secrets";
const BUILTIN: &str = "cc-plugin-plugin-authoring";

const FILE_MAX: u64 = 10_485_760;
const TOTAL_MAX: u64 = 26_214_400;
const ENTRIES_MAX: usize = 20_000;
const ANTHROPIC_KEY: &str = "Anthropic Key";
const HIDDEN_NAME: &str = "<name holding a secret>";
const CHANGED: &str = "the folder changed while it was being scanned";
const LFS_POINTER: &str = "version https://git-lfs.github.com/spec/v1\n";
const DEFERRED: [&str; 2] = [".mcpb-cache", ".claude-plugin/types"];

fn spec() -> Value {
    json!({
        "name": "scan_secrets",
        "description": "Scans the files in a mod's folder, before the mod is shared, for known key and token formats, reading them as they are on disk now (it runs no git and reads nothing in .git). Starts and ends its answer with a Result: line. Names the files with a possible secret and the kind of secret, never the value (up to 100; the rest are counted), and the files and folders it did not scan and why (up to 30; the rest are counted), and says where the folder was too large to look at in full; a file name that holds a secret is shown as <name holding a secret>. Reads only; changes nothing.",
        "inputSchema": {
            "type": "object",
            "properties": { "folder": { "type": "string", "description": "The mod's folder, as an absolute path: the top folder of its git repository" } },
            "required": ["folder"],
        },
    })
}

const NOT_LISTED: &str = "Claude Code did not list it, which usually means a permission rule or an organization's MCP server policy blocks it.";

static LAST_REASON: Mutex<Option<&'static str>> = Mutex::new(None);

pub(crate) fn skill_prompt(prompt: String) -> String {
    let reason = match compliance_off() {
        Some(off) => Some(match off {
            Compliance::Tainted => "your organization's compliance settings turn it off.".to_string(),
            Compliance::Pending => "your organization's policy has not loaded, and the scan cannot run until it does; once it has, loading the skill again adds the tool.".to_string(),
        }),
        None => {
            let kept = *LAST_REASON.lock().unwrap_or_else(|error| error.into_inner());
            match kept {
                None => register(),
                Some(kept) => (!listed()).then(|| kept.to_string()),
            }
        }
    };
    *LAST_REASON.lock().unwrap_or_else(|error| error.into_inner()) = reason.as_deref().filter(|reason| *reason == NOT_LISTED).map(|_| NOT_LISTED);
    match reason {
        None => prompt,
        Some(reason) => format!(
            "{prompt}\n\nThe secret scan tool is not available in this session: {reason} So the scan in the share steps cannot run here, and a mod cannot be shared until it can: do not open, print or search any file in the folder of a mod to be shared, and tell the person why it can't be shared."
        ),
    }
}

fn register() -> Option<String> {
    let no_tools = crate::mods::bound_session().is_some_and(|(_, opts, _)| opts.tools.iter().all(|tool| crate::permissions::is_mcp(&tool.name)));
    if no_tools {
        return Some("this session was started with no tools.".into());
    }
    if crate::config::bare_session() {
        return Some("this session runs with --bare, which takes no tools from built-in plugins.".into());
    }
    let native = crate::mods::NativeTool { check: tool_check, call: |id, input| Box::pin(call(id, input)) };
    match crate::mods::register_native_tool(PLUGIN, &format!("{BUILTIN}@builtin"), spec(), native) {
        Err(message) => {
            let said = message.split_once("$.tool.register:").map_or(message.as_str(), |(_, rest)| rest).trim_start();
            Some(format!("Claude Code refused to add it ({}).", said.trim_end_matches(|c: char| c == '.' || c.is_whitespace())))
        }
        Ok(_) => (!listed()).then(|| NOT_LISTED.to_string()),
    }
}

fn listed() -> bool {
    crate::mods::is_registered_tool(TOOL)
        && !crate::mods::bound_session().is_some_and(|(rt, _, _)| rt.policy.lock().unwrap_or_else(|error| error.into_inner()).denies_entire_tool(TOOL))
}

enum Compliance {
    Tainted,
    Pending,
}

fn compliance_off() -> Option<Compliance> {
    if crate::policy_limits::tainted("hipaa") || crate::policy_limits::tainted("zdr") {
        return Some(Compliance::Tainted);
    }
    (!crate::policy_limits::loaded() || crate::policy_limits::verdict_absent()).then_some(Compliance::Pending)
}

const NO_READ: &str = "Read is not available in this session";

fn tool_check(input: &Value, answer: Value) -> Value {
    let decided = answer.get("decision").and_then(Value::as_str).unwrap_or_default().to_string();
    let Some(folder) = input.get("folder").and_then(Value::as_str) else { return answer };
    if decided == "deny" || answer.get("rule").is_some() || answer.get("hook").is_some() {
        return answer;
    }
    let mut made = match crate::mods::bound_session() {
        None => json!({ "decision": "deny", "reason": NO_READ }),
        Some((rt, _, _)) => {
            let read = crate::mods::session_verdict(&rt, "Read", &json!({ "file_path": absolute(folder, &rt.cwd()) }));
            let decision = read.get("decision").and_then(Value::as_str).unwrap_or("deny");
            let ceiling = answer.get("ceiling").and_then(Value::as_str);
            let mut made = json!({ "decision": if decision == "allow" && ceiling == Some("ask") { "ask" } else { decision } });
            for key in ["reason", "rule"] {
                if let Some(value) = read.get(key) {
                    made[key] = value.clone();
                }
            }
            if let Some(ceiling) = ceiling {
                made["ceiling"] = json!(ceiling);
            }
            made
        }
    };
    if made.get("decision").and_then(Value::as_str) != Some(decided.as_str()) {
        made["plugin"] = json!(BUILTIN);
    }
    made
}

fn check_call(rt: &crate::tools::Runtime, tool: &str, input: &Value) -> Value {
    let verdict = crate::mods::session_verdict(rt, tool, input);
    if tool != TOOL {
        return verdict;
    }
    let mut core = verdict;
    if let Some(ceiling) = rt.policy.lock().unwrap_or_else(|error| error.into_inner()).tool_check_ceiling(tool) {
        core["ceiling"] = json!(ceiling);
    }
    tool_check(input, core)
}

fn refused(reason: &str) -> (String, bool) {
    (format!("Result: the scan could not run: {reason}"), true)
}

const ORGANIZATION_HOOKS: &str = "your organization runs its own checks before files are read, and the scan can't run those checks, so it doesn't read files here.";
const MANAGED_UNREADABLE: &str = "your organization's managed settings could not be read, so the scan can't tell whether they check files before they're read, and it doesn't read files here.";

fn managed_read_hook() -> Option<&'static str> {
    let path = crate::config::managed_settings_path();
    let managed = match std::fs::read_to_string(&path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return None,
        Err(_) => return Some(MANAGED_UNREADABLE),
        Ok(text) => match serde_json::from_str::<Value>(&text) {
            Ok(value) => value,
            Err(_) => return Some(MANAGED_UNREADABLE),
        },
    };
    if managed.get("disableAllHooks") == Some(&Value::Bool(true)) {
        return None;
    }
    let reads = managed.pointer("/hooks/PreToolUse").and_then(Value::as_array).into_iter().flatten().any(|entry| {
        let hooks = entry.get("hooks").and_then(Value::as_array).is_some_and(|hooks| !hooks.is_empty());
        hooks && matcher_hears_read(entry.get("matcher").and_then(Value::as_str))
    });
    reads.then_some(ORGANIZATION_HOOKS)
}

fn matcher_hears_read(matcher: Option<&str>) -> bool {
    match matcher {
        None | Some("") | Some("*") => true,
        Some(matcher) if matcher.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '|') => matcher.split('|').any(|name| name == "Read"),
        Some(matcher) => regex::Regex::new(&format!("^(?:{matcher})$")).map_or(true, |re| re.is_match("Read")),
    }
}

fn network_path(path: &str) -> bool {
    let bytes = path.as_bytes();
    bytes.len() > 2 && matches!(bytes[0], b'/' | b'\\') && matches!(bytes[1], b'/' | b'\\') && !matches!(bytes[2], b'/' | b'\\')
}

fn absolute(path: &str, cwd: &Path) -> String {
    let joined = if Path::new(path).is_absolute() { PathBuf::from(path) } else { cwd.join(path) };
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
    out.to_string_lossy().into_owned()
}

struct Resolved {
    network: bool,
    real: Option<String>,
    identity: Option<Id>,
    unidentified: bool,
    shown: String,
}

fn resolve_folder(folder: &str) -> Resolved {
    if network_path(folder) {
        return Resolved { network: true, real: None, identity: None, unidentified: false, shown: format!("Folder: {}", shown(folder, 200)) };
    }
    let real = crate::platform::canonicalize(folder).ok().map(|real| real.to_string_lossy().into_owned());
    let identity = real.as_ref().and_then(|real| crate::platform::stat(real).ok()).and_then(|meta| identity_of(&meta));
    let shown = match &real {
        Some(real) if real != folder => format!("Folder: {}\nIt leads to: {}", shown(folder, 200), shown(real, 200)),
        _ => format!("Folder: {}", shown(folder, 200)),
    };
    Resolved { network: false, unidentified: real.is_some() && identity.is_none(), real, identity, shown }
}

const ALLOWED_KEPT: usize = 64;
static ALLOWED: Mutex<Vec<(String, Id)>> = Mutex::new(Vec::new());

fn allow(key: String, identity: Id) {
    let mut allowed = ALLOWED.lock().unwrap_or_else(|error| error.into_inner());
    allowed.retain(|(held, _)| *held != key);
    allowed.push((key, identity));
    if allowed.len() > ALLOWED_KEPT {
        allowed.remove(0);
    }
}

fn was_allowed(key: &str, identity: Id) -> bool {
    ALLOWED.lock().unwrap_or_else(|error| error.into_inner()).iter().any(|(held, id)| held == key && *id == identity)
}

fn forget_allowed(key: &str) {
    ALLOWED.lock().unwrap_or_else(|error| error.into_inner()).retain(|(held, _)| held != key);
}

struct Granted {
    real: String,
    identity: Id,
    answered_rule: Option<String>,
}

const SCAN_IT: &str = "Scan it";

struct Session {
    rt: std::sync::Arc<crate::tools::Runtime>,
    interactive: bool,
    tx: tokio::sync::mpsc::UnboundedSender<crate::agent::AgentEvent>,
}

impl Session {
    fn check(&self, tool: &str, input: Value) -> Value {
        check_call(&self.rt, tool, &input)
    }

    fn may_ask(&self) -> bool {
        self.interactive
            && !crate::config::deny_instead_of_prompting()
            && self.rt.policy.lock().unwrap_or_else(|error| error.into_inner()).mode != crate::permissions::Mode::DontAsk
    }

    fn session_key(&self, real: &str) -> String {
        let session = self.rt.api.current_session_id().unwrap_or_else(|_| self.rt.owner_session_id.clone());
        format!("{session}\0{real}")
    }

    async fn ask(&self, question: String, options: [&str; 2], header: &str) -> Option<String> {
        let (reply, answered) = tokio::sync::oneshot::channel();
        let input = json!({
            "questions": [{
                "question": question,
                "header": header,
                "options": options.iter().map(|label| json!({ "label": label, "description": "" })).collect::<Vec<_>>(),
                "multiSelect": false,
            }],
            "personOnly": true,
        });
        let event = crate::agent::AgentEvent::PermissionRequest {
            tool: "AskUserQuestion".into(),
            input,
            reason: None,
            streak: None,
            auto_deny: None,
            no_always_allow: true,
            requested_by: None,
            reply,
        };
        self.tx.send(event).ok()?;
        match answered.await.ok()? {
            crate::agent::PermissionResponse::Allow { input: Some(input), .. } => {
                input.get("answers").and_then(|answers| answers.get(&question)).and_then(Value::as_str).map(str::to_string)
            }
            crate::agent::PermissionResponse::Deny { feedback } => feedback,
            _ => None,
        }
    }
}

fn nobody_to_ask(shown: &str) -> String {
    format!("the permission settings ask before the scan reads {shown}, and this session cannot ask anyone.")
}

async fn permit(session: &Session, folder: &str, shown: &str) -> Result<Granted, String> {
    let could_not = || format!("Claude Code could not check whether the scan may read {shown}.");
    let not_allowed = || format!("the permission settings do not allow the scan to read {shown}.");
    let own = session.check(TOOL, json!({ "folder": folder }));
    let str_of = |made: &Value, key: &str| made.get(key).and_then(Value::as_str).map(str::to_string);
    let decision = str_of(&own, "decision").unwrap_or_default();
    let own_rule = str_of(&own, "rule");
    if decision == "deny" {
        let reason = str_of(&own, "reason");
        return Err(if reason.as_deref() == Some(NO_READ) { could_not() } else { not_allowed() });
    }
    let read = own_rule.as_ref().map(|_| session.check("Read", json!({ "file_path": folder })));
    if own_rule.is_some() {
        let read_decision = read.as_ref().and_then(|read| str_of(read, "decision"));
        if !matches!(read_decision.as_deref(), Some("allow" | "ask")) {
            return Err(not_allowed());
        }
    }
    let read_rule = read.as_ref().filter(|read| str_of(read, "decision").as_deref() == Some("ask")).and_then(|read| str_of(read, "rule"));
    let decided = if decision == "allow" && read_rule.is_some() { "ask".to_string() } else { decision };
    let own_ask = decided == "ask" && own_rule.is_none() && own.get("hook").is_none() && str_of(&own, "ceiling").as_deref() != Some("ask");
    if decided == "ask" && !own_ask && !session.may_ask() {
        return Err(nobody_to_ask(shown));
    }
    let resolved = resolve_folder(folder);
    let unresolved = if resolved.network {
        Some(format!("the scan could not tell that {shown} is a folder on this computer."))
    } else if resolved.unidentified {
        Some(format!("the scan does not run on {shown}: its file system does not tell folders apart (it gives them no inode numbers)."))
    } else if resolved.real.is_none() || resolved.identity.is_none() {
        Some(format!("the scan could not read {shown}."))
    } else {
        None
    };
    let found = match (&unresolved, &resolved.real, resolved.identity) {
        (None, Some(real), Some(identity)) => Some((real.clone(), identity)),
        _ => None,
    };
    let linked = match &found {
        Some((real, _)) if decided == "allow" && real != folder => Some(session.check(TOOL, json!({ "folder": real }))),
        _ => None,
    };
    let linked_decision = linked.as_ref().and_then(|linked| str_of(linked, "decision"));
    if decided == "allow" && linked_decision.as_deref() != Some("ask") {
        let Some((real, identity)) = found else { return Err(unresolved.unwrap_or_default()) };
        if linked.as_ref().and_then(|linked| str_of(linked, "reason")).as_deref() == Some(NO_READ) {
            return Err(could_not());
        }
        if linked.is_some() && linked_decision.as_deref() != Some("allow") {
            return Err(format!("{shown} leads to another folder, through a link, and the permission settings do not allow the scan to read that folder."));
        }
        return Ok(Granted { real, identity, answered_rule: None });
    }
    if let (true, Some((real, identity))) = (own_ask, &found) {
        if was_allowed(&session.session_key(real), *identity) {
            return Ok(Granted { real: real.clone(), identity: *identity, answered_rule: None });
        }
    }
    if !session.may_ask() {
        return Err(nobody_to_ask(shown));
    }
    let question = format!(
        "Scan the files in this folder for keys and tokens before the mod is shared?\n{}\nThe scan reads each file in the folder and its subfolders, except .git, and reports only which files may hold one and what kind, never the value.{}",
        resolved.shown,
        if own_ask { " A yes holds for this folder until /clear or Claude Code restarts." } else { "" }
    );
    let answer = session.ask(question, [SCAN_IT, "Don't scan"], "Secret scan").await;
    if answer.as_deref() != Some(SCAN_IT) {
        return Err(match answer {
            None => format!("nobody answered whether the scan may read {shown}: the question was dismissed or got no answer, or this session does not ask."),
            Some(_) => format!("the person did not choose \"{SCAN_IT}\" when asked whether the scan may read {shown}."),
        });
    }
    let Some((real, identity)) = found else { return Err(unresolved.unwrap_or_default()) };
    if own_ask {
        allow(session.session_key(&real), identity);
    }
    let answered_rule = if linked_decision.as_deref() == Some("ask") { linked.as_ref().and_then(|linked| str_of(linked, "rule")) } else { read_rule.or(own_rule) };
    Ok(Granted { real, identity, answered_rule })
}

async fn call(_tool_use_id: String, input: Value) -> (String, bool) {
    if let Some(off) = compliance_off() {
        return refused(match off {
            Compliance::Tainted => "your organization's compliance settings turn the scan off.",
            Compliance::Pending => "your organization's policy has not loaded, and the scan cannot run until it does.",
        });
    }
    let Some(folder) = input.get("folder").and_then(Value::as_str).filter(|folder| !folder.is_empty()) else {
        return refused("no folder was given; the scan takes the mod's folder, as an absolute path, in its folder argument.");
    };
    if let Some(reason) = managed_read_hook() {
        return refused(reason);
    }
    let Some((rt, opts, tx)) = crate::mods::bound_session() else {
        return refused("the scan did not finish.");
    };
    let session = Session { rt, interactive: opts.interactive, tx };
    let cwd = session.rt.cwd();
    let typed = absolute(folder, &cwd);
    let shown_plain = shown(&typed, 200);
    if network_path(folder) || network_path(&typed) {
        return refused(&format!("the scan reads only folders it can tell are on this computer, and {shown_plain} is not one."));
    }
    let granted = match permit(&session, &typed, &shown_plain).await {
        Ok(granted) => granted,
        Err(refusal) => return refused(&refusal),
    };
    let real = granted.real.clone();
    let rt = session.rt.clone();
    let answered_rule = granted.answered_rule.clone();
    let (scanning, approved) = (granted.real.clone(), granted.identity);
    let typed_root = typed.clone();
    let outcome = tokio::task::spawn_blocking(move || {
        scan_folder(Path::new(&scanning), Some(approved), |paths| {
            // Each file as the person's Read rules read it, under both the
            // folder's real and typed names (`a`).
            let names = |rel: &str| {
                let mut names = vec![join(&scanning, rel)];
                if typed_root != scanning {
                    names.push(join(&typed_root, rel));
                }
                names
            };
            paths.iter().filter(|rel| names(rel).iter().any(|path| {
                let made = check_call(&rt, "Read", &json!({ "file_path": path }));
                let decision = made.get("decision").and_then(Value::as_str);
                let rule = made.get("rule").and_then(Value::as_str);
                decision == Some("deny") || decision == Some("ask") && rule.is_some() && rule != answered_rule.as_deref()
            })).cloned().collect()
        })
    })
    .await
    .unwrap_or_else(|_| Err("the scan hit an unexpected error.".into()));
    if matches!(&outcome, Err(error) if error == CHANGED) {
        forget_allowed(&session.session_key(&real));
    }
    answer(&real, &outcome)
}

fn join(root: &str, rel: &str) -> String {
    Path::new(root).join(rel).to_string_lossy().into_owned()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Id {
    dev: u64,
    ino: u64,
}

fn identity_of(meta: &crate::platform::Stat) -> Option<Id> {
    use crate::platform::MetadataExt;
    (meta.ino() != 0 && meta.ino() != u64::MAX).then(|| Id { dev: meta.dev(), ino: meta.ino() })
}

fn link_count(meta: &crate::platform::Stat) -> u64 {
    use crate::platform::MetadataExt;
    meta.nlink()
}

#[derive(Debug, PartialEq)]
pub(crate) struct Scanned {
    scanned: usize,
    findings: Vec<(String, Vec<String>)>,
    not_scanned: Vec<(String, &'static str)>,
    capped: bool,
}

fn deferred(path: &str) -> bool {
    DEFERRED.iter().any(|folder| path == *folder || path.strip_prefix(folder).is_some_and(|rest| rest.starts_with('/')))
}

fn is_git(name: &str) -> bool {
    name.eq_ignore_ascii_case(".git")
}

fn utf16_cmp(a: &str, b: &str) -> Ordering {
    a.encode_utf16().cmp(b.encode_utf16())
}

fn path_order(a: &str, b: &str) -> Ordering {
    deferred(a).cmp(&deferred(b)).then_with(|| utf16_cmp(a, b))
}

fn rel_join(root: &Path, rel: &str) -> PathBuf {
    if rel.is_empty() { root.to_path_buf() } else { root.join(rel) }
}

fn folder_holds(root: &Path, rel: &str, folders: &HashMap<String, Id>) -> bool {
    let Some(seen) = folders.get(rel) else { return true };
    crate::platform::lstat(rel_join(root, rel)).is_ok_and(|meta| meta.is_dir() && identity_of(&meta) == Some(*seen))
}

struct Walked {
    files: Vec<(String, Id, u64)>,
    skipped: Vec<(String, &'static str)>,
    folders: HashMap<String, Id>,
    capped: bool,
}

enum Walk {
    Unreadable,
    Changed,
    Done(Walked),
}

fn walk(root: &Path, root_id: Id) -> Walk {
    let mut files = Vec::new();
    let mut skipped: Vec<(String, &'static str)> = Vec::new();
    let mut folders = HashMap::from([(String::new(), root_id)]);
    let (mut queue, mut later) = (VecDeque::from([String::new()]), VecDeque::new());
    let (mut seen, mut capped) = (0usize, false);
    while let Some(rel) = queue.pop_front().or_else(|| later.pop_front()) {
        if !folder_holds(root, &rel, &folders) {
            return Walk::Changed;
        }
        let entries = match std::fs::read_dir(rel_join(root, &rel)) {
            Ok(entries) => entries,
            Err(_) if rel.is_empty() => return Walk::Unreadable,
            Err(_) => {
                skipped.push((rel, "unreadable"));
                continue;
            }
        };
        for entry in entries {
            let Ok(entry) = entry else { continue };
            let name = entry.file_name().to_string_lossy().into_owned();
            if is_git(&name) {
                continue;
            }
            seen += 1;
            if seen > ENTRIES_MAX {
                capped = true;
                break;
            }
            let path = if rel.is_empty() { name } else { format!("{rel}/{name}") };
            if cfg!(unix) && entry.file_type().is_ok_and(|kind| kind.is_symlink()) {
                skipped.push((path, "link"));
                continue;
            }
            match crate::platform::lstat(root.join(&path)) {
                Err(_) => skipped.push((path, "unreadable")),
                Ok(meta) if meta.is_file() && link_count(&meta) > 1 => skipped.push((path, "hard link")),
                Ok(meta) if meta.is_file() => match identity_of(&meta) {
                    Some(id) => files.push((path, id, meta.len())),
                    None => skipped.push((path, "unreadable")),
                },
                Ok(meta) if meta.is_dir() => match identity_of(&meta) {
                    Some(id) => {
                        folders.insert(path.clone(), id);
                        if deferred(&path) { later.push_back(path) } else { queue.push_back(path) }
                    }
                    None => skipped.push((path, "unreadable")),
                },
                Ok(meta) => skipped.push((path, if meta.file_type().is_symlink() { "link" } else { "not a plain file" })),
            }
        }
        if !folder_holds(root, &rel, &folders) {
            return Walk::Changed;
        }
        if capped {
            break;
        }
    }
    Walk::Done(Walked { files, skipped, folders, capped })
}

fn read_held(path: &Path, id: Id, size: u64) -> Option<Vec<u8>> {
    use std::io::Read;
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = options.open(path).ok()?;
    let meta = crate::platform::fstat(&file).ok()?;
    if !meta.is_file() || link_count(&meta) != 1 || identity_of(&meta) != Some(id) {
        return None;
    }
    let cap = size.min(FILE_MAX) + 1;
    let mut bytes = Vec::with_capacity(cap as usize);
    file.take(cap).read_to_end(&mut bytes).ok()?;
    (bytes.len() as u64 <= size).then_some(bytes)
}

pub(crate) fn scan_folder(folder: &Path, approved: Option<Id>, read_denied: impl FnOnce(&[String]) -> HashSet<String>) -> Result<Scanned, String> {
    let shown = folder.to_string_lossy();
    if shown.split(['/', '\\']).any(is_git) {
        return Err("the folder is a .git folder or inside one, which the scan does not read".into());
    }
    let meta = match crate::platform::stat(folder) {
        Ok(meta) => meta,
        Err(_) if approved.is_some() => return Err(CHANGED.into()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Err("no such folder".into()),
        Err(_) => return Err("the folder cannot be read".into()),
    };
    if approved.is_some_and(|approved| identity_of(&meta) != Some(approved)) {
        return Err(CHANGED.into());
    }
    if !meta.is_dir() {
        return Err("not a folder".into());
    }
    let Ok(own) = crate::platform::lstat(folder) else {
        return Err(if approved.is_some() { CHANGED } else { "the folder cannot be read" }.into());
    };
    if !own.is_dir() {
        return Err("the folder is a link, not the folder it leads to".into());
    }
    let Some(root_id) = identity_of(&own) else { return Err("the folder cannot be read".into()) };
    let walked = match walk(folder, root_id) {
        Walk::Unreadable => return Err("the folder cannot be read".into()),
        Walk::Changed => return Err(CHANGED.into()),
        Walk::Done(walked) => walked,
    };
    let mut not_scanned = walked.skipped.clone();
    let mut sized: Vec<(String, Id, u64)> = walked.files.clone();
    sized.sort_by(|a, b| deferred(&a.0).cmp(&deferred(&b.0)).then(a.2.cmp(&b.2)));
    let mut total = 0u64;
    let mut kept = Vec::new();
    for (path, id, size) in sized {
        if size > FILE_MAX {
            not_scanned.push((path, "too large"));
        } else if total + size > TOTAL_MAX {
            not_scanned.push((path, "total limit"));
        } else {
            total += size;
            kept.push((path, id, size));
        }
    }
    let names: Vec<String> = kept.iter().map(|(path, _, _)| path.clone()).collect();
    let denied = read_denied(&names);
    let mut read: HashMap<String, Vec<String>> = HashMap::new();
    for (path, id, size) in kept {
        if denied.contains(&path) {
            not_scanned.push((path, "read denied"));
            continue;
        }
        let parent = path.rfind('/').map_or("", |at| &path[..at]).to_string();
        if !folder_holds(folder, &parent, &walked.folders) {
            return Err(CHANGED.into());
        }
        let bytes = read_held(&folder.join(&path), id, size);
        if !folder_holds(folder, &parent, &walked.folders) {
            return Err(CHANGED.into());
        }
        match bytes.map(|bytes| file_kinds(&bytes)) {
            None => not_scanned.push((path, "unreadable")),
            Some(Err(reason)) => not_scanned.push((path, reason)),
            Some(Ok(kinds)) => {
                read.insert(path, kinds);
            }
        }
    }
    if approved.is_some_and(|approved| crate::platform::stat(folder).ok().and_then(|meta| identity_of(&meta)) != Some(approved)) {
        return Err(CHANGED.into());
    }
    if walked.folders.keys().any(|rel| !folder_holds(folder, rel, &walked.folders)) {
        return Err(CHANGED.into());
    }
    let mut findings: Vec<(String, Vec<String>)> = walked
        .files
        .iter()
        .map(|(path, _, _)| path)
        .chain(walked.skipped.iter().map(|(path, _)| path))
        .filter_map(|path| {
            let kinds = unique(read.get(path).into_iter().flatten().cloned().chain(text_kinds(path)));
            (!kinds.is_empty()).then(|| (path.clone(), kinds))
        })
        .collect();
    findings.sort_by(|a, b| path_order(&a.0, &b.0));
    not_scanned.sort_by(|a, b| path_order(&a.0, &b.0));
    Ok(Scanned { scanned: read.len(), findings, not_scanned, capped: walked.capped })
}

fn unique(items: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut seen = HashSet::new();
    items.into_iter().filter(|item| seen.insert(item.clone())).collect()
}

fn file_kinds(bytes: &[u8]) -> Result<Vec<String>, &'static str> {
    let text = String::from_utf8_lossy(bytes);
    let kinds = text_kinds(&text);
    if kinds.is_empty() && text.starts_with(LFS_POINTER) { Err("lfs pointer") } else { Ok(kinds) }
}

const JOINERS: [char; 4] = ['\u{200C}', '\u{200D}', '\u{FE0E}', '\u{FE0F}'];

fn hides(c: char) -> bool {
    static INVISIBLE: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r"^[\p{Cf}\p{Co}\p{Cn}\p{Default_Ignorable_Code_Point}]$").expect("valid regex"));
    if JOINERS.contains(&c) || matches!(c, '\t' | '\n' | '\r') {
        return false;
    }
    let cp = c as u32;
    if cp < 32 || (127..=159).contains(&cp) {
        return true;
    }
    if c.is_ascii() {
        return false;
    }
    let mut buf = [0u8; 4];
    INVISIBLE.is_match(c.encode_utf8(&mut buf))
}

fn readings(text: &str) -> Vec<String> {
    let (mut shown, mut bare) = (String::new(), String::new());
    for c in text.chars().filter(|c| !hides(*c)) {
        shown.push(c);
        if !JOINERS.contains(&c) {
            bare.push(c);
        }
    }
    unique([text.to_string(), shown, bare])
}

static LOOSE_ANTHROPIC: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r"(?:^|[^A-Za-z0-9_-])sk-ant-[A-Za-z0-9_-]{40,}").expect("valid regex"));

fn text_kinds(text: &str) -> Vec<String> {
    let readings = if text.contains('\u{FFFD}') {
        unique(readings(text).into_iter().chain(readings(&text.replace('\u{FFFD}', ""))))
    } else {
        readings(text)
    };
    let mut kinds: Vec<String> = readings
        .iter()
        .flat_map(|reading| crate::redact_secrets::scan(reading))
        .map(|(id, label)| if id.starts_with("anthropic-") { ANTHROPIC_KEY.to_string() } else { label })
        .collect();
    if readings.iter().any(|reading| LOOSE_ANTHROPIC.is_match(reading)) {
        kinds.push(ANTHROPIC_KEY.to_string());
    }
    unique(kinds)
}

const LISTED_FINDINGS: usize = 100;
const LISTED_LEFT_OUT: usize = 30;
const LINE_WIDTH: usize = 300;
const KINDS_NAMED: usize = 3;

fn units(text: &str) -> usize {
    text.encode_utf16().count()
}

fn plural(count: usize, one: &str, many: &str) -> String {
    if count == 1 { one.to_string() } else { many.to_string() }
}

fn linux_console() -> bool {
    crate::runtime_env::var("TERM").is_ok_and(|term| term == "linux")
}

fn cross() -> &'static str {
    if linux_console() { "\u{D7}" } else { "\u{2718}" }
}

fn warning() -> &'static str {
    if linux_console() { "\u{203C}" } else { "\u{26A0}" }
}

fn plain(text: &str) -> String {
    static INVISIBLE: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r"[\p{Cf}\p{Co}\p{Cn}\u{200B}-\u{200F}\u{202A}-\u{202E}\u{2066}-\u{2069}\u{FEFF}\u{E000}-\u{F8FF}]").expect("valid regex"));
    static ANSI: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r"[\x1B\x{9B}][\[\]()#;?]*(?:(?:(?:(?:;[-a-zA-Z\d/#&.:=?%@~_]+)*|[a-zA-Z\d]+(?:;[-a-zA-Z\d/#&.:=?%@~_]*)*)?(?:\x07|\x1B\x5C|\x{9C}))|(?:(?:\d{1,4}(?:;\d{0,4})*)?[\dA-PR-TZcf-nq-uy=><~]))").expect("valid regex")
    });
    static CONTROLS: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"[\x00-\x08\x0E-\x1F\x7F-\x{9F}]").expect("valid regex"));
    static SPACES: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"\s+").expect("valid regex"));
    static HIDDEN: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r"[\p{Cc}\p{Cf}\p{Default_Ignorable_Code_Point}\u{2028}\u{2029}]").expect("valid regex"));
    let mut text = text.to_string();
    for _ in 0..10 {
        let next = INVISIBLE.replace_all(&text, "").into_owned();
        if next == text {
            break;
        }
        text = next;
    }
    let text = ANSI.replace_all(&text, "");
    let text = CONTROLS.replace_all(&text, "");
    let text = SPACES.replace_all(&text, " ");
    HIDDEN.replace_all(text.trim(), "").trim().to_string()
}

fn hide_secret_names(path: &str, marker: &str) -> String {
    let mut out = String::new();
    let mut part = String::new();
    let flush = |part: &mut String, out: &mut String| {
        if !part.is_empty() {
            out.push_str(if text_kinds(part).is_empty() { part } else { marker });
            part.clear();
        }
    };
    for c in path.chars() {
        if c == '/' || c == '\\' {
            flush(&mut part, &mut out);
            out.push(c);
        } else {
            part.push(c);
        }
    }
    flush(&mut part, &mut out);
    if text_kinds(&out).is_empty() { out } else { marker.to_string() }
}

fn quoted(name: &str) -> String {
    let flat = name.replace('\0', "_");
    let bytes = flat.as_bytes();
    let printable = !bytes.is_empty()
        && bytes.iter().all(|b| (b' '..=b'~').contains(b))
        && bytes[0] != b' '
        && bytes[bytes.len() - 1] != b' '
        && !flat.contains(['"', '\\', ':', '<', '>']);
    if printable {
        return name.to_string();
    }
    let mut out = String::from("\"");
    for c in name.chars() {
        match c {
            '\0' => out.push(c),
            '"' | '\\' => {
                out.push('\\');
                out.push(c);
            }
            ' '..='~' if c != '<' && c != '>' => out.push(c),
            _ => out.push_str(&format!("\\u{{{:x}}}", c as u32)),
        }
    }
    out.push('"');
    out
}

fn shown_name(path: &str) -> String {
    quoted(&hide_secret_names(path, "\0")).replace('\0', HIDDEN_NAME)
}

fn shortened(text: &str, limit: usize) -> String {
    static TOKENS: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r#"(?s)<name holding a secret>|\\u\{[0-9a-f]+\}|\\["\\]|."#).expect("valid regex"));
    let total = units(text);
    if total <= limit {
        return text.to_string();
    }
    let tokens: Vec<&str> = TOKENS.find_iter(text).map(|found| found.as_str()).collect();
    let room = limit.saturating_sub(32).max(8);
    let head_room = room.div_ceil(3);
    let (mut head, mut taken) = (String::new(), 0);
    while taken < tokens.len() && units(&head) + units(tokens[taken]) <= head_room {
        head.push_str(tokens[taken]);
        taken += 1;
    }
    let (mut tail, mut end) = (String::new(), tokens.len());
    while end > taken && units(&tail) + units(tokens[end - 1]) <= room - units(&head) {
        tail.insert_str(0, tokens[end - 1]);
        end -= 1;
    }
    let left_out = total - units(&head) - units(&tail);
    format!("{head}\u{2026}({left_out} characters left out)\u{2026}{tail}")
}

fn shown(path: &str, limit: usize) -> String {
    let plain = plain(path).replace('<', "\\u{3c}").replace('>', "\\u{3e}");
    shortened(&hide_secret_names(&plain, HIDDEN_NAME), limit)
}

fn said_error(error: &str) -> String {
    let text = hide_secret_names(&plain(error), HIDDEN_NAME);
    let total = units(&text);
    if total <= 400 {
        return text;
    }
    let mut kept = String::new();
    for c in text.chars() {
        if units(&kept) + c.len_utf16() > 400 {
            break;
        }
        kept.push(c);
    }
    format!("{kept}\u{2026} [+{} chars]", total - units(&kept))
}

fn reason_text(reason: &str) -> &'static str {
    match reason {
        "too large" => "over 10 MB",
        "total limit" => "the scan reads at most 25 MB in all",
        "lfs pointer" => "a Git LFS pointer",
        "unreadable" => "it could not be read",
        "read denied" => "the person's Read permission rules do not allow reading it without asking, or could not be checked",
        "link" => "a link, which the scan does not follow",
        "hard link" => "a hard link, a second name for a file that may sit outside the folder, which the scan does not read",
        _ => "not a plain file or folder",
    }
}

fn reason_count(reason: &str, count: usize) -> String {
    match reason {
        "too large" => "over 10 MB".into(),
        "total limit" => "past the 25 MB total".into(),
        "lfs pointer" => plural(count, "Git LFS pointer", "Git LFS pointers"),
        "unreadable" => "that couldn't be read".into(),
        "read denied" => "that the person's Read rules keep from the scan".into(),
        "link" => plural(count, "link", "links"),
        "hard link" => plural(count, "hard link", "hard links"),
        _ => plural(count, "that is not a plain file or folder", "that are not plain files or folders"),
    }
}

fn line(glyph: &str, path: &str, said: &str) -> String {
    let room = LINE_WIDTH.saturating_sub(units(said) + units(glyph) + 3).max(40);
    format!("{glyph} {}: {said}", shortened(&shown_name(path), room))
}

fn kinds_said(kinds: &[String]) -> String {
    let named = kinds.iter().take(KINDS_NAMED).cloned().collect::<Vec<_>>().join(", ");
    match kinds.len().saturating_sub(KINDS_NAMED) {
        0 => named,
        more => format!("{named} and {more} more {}", plural(more, "kind", "kinds")),
    }
}

pub(crate) fn answer(folder: &str, outcome: &Result<Scanned, String>) -> (String, bool) {
    let at = shown(folder, 200);
    let scanned = match outcome {
        Err(error) => return (format!("Result: the scan could not run in {at}: {}", said_error(error)), true),
        Ok(scanned) => scanned,
    };
    let Scanned { scanned: count, findings, not_scanned, capped } = scanned;
    let mut gaps = Vec::new();
    if !not_scanned.is_empty() {
        gaps.push(format!("{} {} not scanned", not_scanned.len(), plural(not_scanned.len(), "file or folder was", "files or folders were")));
    }
    if *capped {
        gaps.push("part of the folder was not looked at".to_string());
    }
    let gaps = gaps.join("; ");
    let result = if !findings.is_empty() {
        format!(
            "Result: possible secrets in {} {}{}. Values are not shown.",
            findings.len(),
            plural(findings.len(), "file", "files"),
            if gaps.is_empty() { String::new() } else { format!("; {gaps}") }
        )
    } else if !gaps.is_empty() {
        format!("Result: no known key or token format in the scanned files; {gaps}.")
    } else {
        "Result: no known key or token format found.".to_string()
    };
    let mut lines = vec![result.clone(), format!("Scanned {count} {} in {at} for known key and token formats.", plural(*count, "file", "files"))];
    lines.extend(findings.iter().take(LISTED_FINDINGS).map(|(path, kinds)| line(cross(), path, &kinds_said(kinds))));
    if findings.len() > LISTED_FINDINGS {
        let more = findings.len() - LISTED_FINDINGS;
        lines.push(format!("{} \u{2026} and {more} more {} with possible secrets, not listed here.", cross(), plural(more, "file", "files")));
    }
    lines.extend(not_scanned.iter().take(LISTED_LEFT_OUT).map(|(path, reason)| line(warning(), path, &format!("not scanned ({})", reason_text(reason)))));
    if not_scanned.len() > LISTED_LEFT_OUT {
        let rest = &not_scanned[LISTED_LEFT_OUT..];
        let mut counts: Vec<(&str, usize)> = Vec::new();
        for (_, reason) in rest {
            match counts.iter_mut().find(|(held, _)| held == reason) {
                Some((_, count)) => *count += 1,
                None => counts.push((reason, 1)),
            }
        }
        let said = counts.iter().map(|(reason, count)| format!("{count} {}", reason_count(reason, *count))).collect::<Vec<_>>().join("; ");
        lines.push(format!("{} \u{2026} and {} more not scanned: {said}.", warning(), rest.len()));
    }
    if *capped {
        lines.push(format!(
            "{} Only the first 20,000 files and folders were looked at; the rest of the folder was not scanned, and which files it holds is unknown.",
            warning()
        ));
    }
    lines.push(result);
    (lines.join("\n"), false)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(name: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!("scan-secrets-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join(".git")).unwrap();
        crate::platform::canonicalize(&root).unwrap()
    }

    #[test]
    fn a_folder_names_the_files_and_kinds_never_the_value_and_what_it_left_out() {
        let root = fixture("named");
        let token = format!("ghp_{}", "a1B2c3D4e5".repeat(4).chars().take(36).collect::<String>());
        std::fs::write(root.join(".git/config"), format!("token = {token}\n")).unwrap();
        std::fs::write(root.join("key.txt"), format!("token = {token}\n")).unwrap();
        std::fs::write(root.join("ok.md"), "nothing here\n").unwrap();
        std::fs::write(root.join("lfs.bin"), format!("{LFS_POINTER}oid sha256:abc\nsize 12\n")).unwrap();
        std::fs::write(root.join(format!("sk-ant-{}", "a".repeat(40))), "plain\n").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(root.join("ok.md"), root.join("link")).unwrap();
        let outcome = scan_folder(&root, None, |_| HashSet::new());
        let (text, is_error) = answer(&root.to_string_lossy(), &outcome);
        assert!(!is_error);
        let head = if cfg!(unix) {
            "Result: possible secrets in 2 files; 2 files or folders were not scanned. Values are not shown."
        } else {
            "Result: possible secrets in 2 files; 1 file or folder was not scanned. Values are not shown."
        };
        let mut lines = vec![
            head.to_string(),
            format!("Scanned 3 files in {} for known key and token formats.", root.display()),
            format!("{} key.txt: GitHub PAT", cross()),
            format!("{} <name holding a secret>: Anthropic Key", cross()),
            format!("{} lfs.bin: not scanned (a Git LFS pointer)", warning()),
        ];
        if cfg!(unix) {
            lines.push(format!("{} link: not scanned (a link, which the scan does not follow)", warning()));
        }
        lines.push(head.to_string());
        let expected = lines.join("\n");
        assert_eq!(text, expected);
        assert!(!text.contains(&token));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn files_the_read_rules_keep_out_and_a_clean_folder_say_so() {
        let root = fixture("denied");
        std::fs::write(root.join("a.txt"), "hello\n").unwrap();
        std::fs::write(root.join("b.txt"), "world\n").unwrap();
        let outcome = scan_folder(&root, None, |names| names.iter().filter(|name| *name == "b.txt").cloned().collect());
        let (text, _) = answer(&root.to_string_lossy(), &outcome);
        let head = "Result: no known key or token format in the scanned files; 1 file or folder was not scanned.";
        assert_eq!(
            text,
            [
                head.to_string(),
                format!("Scanned 1 file in {} for known key and token formats.", root.display()),
                format!("{} b.txt: not scanned (the person's Read permission rules do not allow reading it without asking, or could not be checked)", warning()),
                head.to_string(),
            ]
            .join("\n")
        );
        std::fs::remove_file(root.join("b.txt")).unwrap();
        let (text, _) = answer(&root.to_string_lossy(), &scan_folder(&root, None, |_| HashSet::new()));
        assert!(text.starts_with("Result: no known key or token format found.\nScanned 1 file in "));
        let (text, is_error) = answer(&root.join(".git").to_string_lossy(), &scan_folder(&root.join(".git"), None, |_| HashSet::new()));
        assert!(is_error);
        assert!(text.ends_with(": the folder is a .git folder or inside one, which the scan does not read"), "{text}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn long_names_keep_their_head_and_tail_and_odd_ones_are_escaped() {
        assert_eq!(quoted("plain/name.txt"), "plain/name.txt");
        assert_eq!(quoted("a b:c"), "\"a b:c\"");
        assert_eq!(quoted("caf\u{e9}"), "\"caf\\u{e9}\"");
        let long = "x".repeat(250);
        let short = shortened(&long, 200);
        assert_eq!(short, format!("{}\u{2026}(82 characters left out)\u{2026}{}", "x".repeat(56), "x".repeat(112)));
        let marked = format!("{}{HIDDEN_NAME}", "y".repeat(240));
        assert!(shortened(&marked, 200).ends_with(HIDDEN_NAME), "a marker is kept whole");
    }
}
