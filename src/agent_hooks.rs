use serde_json::{Map, Value};

use crate::agents::{AgentDef, AgentSource};
use crate::plugin_hooks::{guard_keys, is_single_matcher, EVENTS};

const GUARDS: [&str; 2] = ["PreToolUse", "PermissionRequest"];

pub(crate) const GUARD_NOTE: &str = "a PreToolUse/PermissionRequest hook that cannot be loaded may be what guards the permissions declared beside it, so nothing it sits in is applied until the entry is fixed or removed";

const UNSCANNED: [&str; 3] = ["metadata", "mcpServers", "lspServers"];

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Surface {
    MainThread,
    Subagent,
}

pub fn from_frontmatter(frontmatter: &Map<String, Value>, name: &str) -> Result<Option<Value>, ()> {
    if top_level_guards(frontmatter) {
        log(&format!("Agent '{name}': PreToolUse/PermissionRequest is declared at the frontmatter top level, outside \"hooks\" \u{2014} {GUARD_NOTE}"));
        return Err(());
    }
    let Some(hooks) = frontmatter.get("hooks").filter(|hooks| js_truthy(hooks)) else {
        return Ok(None);
    };
    let mut hooks = hooks.clone();
    let name = sanitize(name);
    let checked = check_events(&mut hooks);
    for note in &checked.notes {
        log(&format!("Agent '{name}': {note}"));
    }
    if !checked.unloadable.is_empty() {
        log(&format!("Agent '{name}' not loaded: {} \u{2014} {GUARD_NOTE}", checked.unloadable.join("; ")));
        return Err(());
    }
    if !hooks.is_object() {
        let issue = serde_json::json!([{
            "expected": "record",
            "code": "invalid_type",
            "path": [],
            "message": format!("Invalid input: expected record, received {}", parsed_type(Some(&hooks))),
        }]);
        log(&format!("Invalid hooks in agent '{name}': {}", serde_json::to_string_pretty(&issue).unwrap_or_default()));
        return Err(());
    }
    Ok(Some(hooks))
}

pub(crate) fn skill_from_frontmatter(frontmatter: &Map<String, Value>, name: &str, report: bool) -> Result<Option<Value>, ()> {
    if top_level_guards(frontmatter) {
        if report {
            crate::skills::debug_log_at("ERROR", &format!("Skill '{name}': PreToolUse/PermissionRequest is declared at the frontmatter top level, outside \"hooks\" \u{2014} {GUARD_NOTE}"));
        }
        return Err(());
    }
    let Some(hooks) = frontmatter.get("hooks").filter(|hooks| js_truthy(hooks)) else {
        return Ok(None);
    };
    let mut hooks = hooks.clone();
    let checked = check_events(&mut hooks);
    if report {
        for note in &checked.notes {
            crate::skills::debug_log_at("WARN", &format!("Skill '{name}': {note}"));
        }
    }
    if !checked.unloadable.is_empty() {
        if report {
            crate::skills::debug_log_at("ERROR", &format!(
                "Skill '{name}': {} \u{2014} {GUARD_NOTE} (the skill loads with no hooks and no allowed-tools)",
                checked.unloadable.join("; ")
            ));
        }
        return Err(());
    }
    if !hooks.is_object() {
        if report {
            let issue = serde_json::json!([{
                "expected": "record",
                "code": "invalid_type",
                "path": [],
                "message": format!("Invalid input: expected record, received {}", parsed_type(Some(&hooks))),
            }]);
            log(&format!("Invalid hooks in skill '{name}': {}", serde_json::to_string_pretty(&issue).unwrap_or_default()));
        }
        return Err(());
    }
    Ok(Some(hooks))
}

pub fn cli_issue(prefix: &str, hooks: &Value) -> Option<String> {
    let (path, message) = schema_issues(hooks).into_iter().next()?;
    Some(if path.is_empty() { format!("{prefix}: {message}") } else { format!("{prefix}.{path}: {message}") })
}

pub(crate) fn schema_issues(hooks: &Value) -> Vec<(String, String)> {
    let Some(events) = hooks.as_object() else {
        return vec![(String::new(), format!("Invalid input: expected record, received {}", parsed_type(Some(hooks))))];
    };
    let below = |prefix: &str, issue: Issue| {
        (if issue.path.is_empty() { prefix.to_string() } else { format!("{prefix}.{}", issue.path) }, issue.message)
    };
    let mut issues = Vec::new();
    for (event, groups) in events {
        if !EVENTS.contains(&event.as_str()) {
            issues.push((event.clone(), "Invalid key in record".to_string()));
            continue;
        }
        let Some(groups) = groups.as_array() else {
            issues.push((event.clone(), format!("Invalid input: expected array, received {}", parsed_type(Some(groups)))));
            continue;
        };
        for (index, group) in groups.iter().enumerate() {
            let path = format!("{event}.{index}");
            let Some(group) = group.as_object() else {
                issues.push((path, format!("Invalid input: expected object, received {}", parsed_type(Some(group)))));
                continue;
            };
            issues.extend(group_issues(group, false).into_iter().map(|issue| below(&path, issue)));
            for (at, hook) in group.get("hooks").and_then(Value::as_array).into_iter().flatten().enumerate() {
                let at = format!("{path}.hooks.{at}");
                issues.extend(hook_entry_issues(hook).into_iter().map(|issue| below(&at, issue)));
            }
        }
    }
    issues
}

pub(crate) fn settings_prepass(hooks: &mut Value) -> bool {
    let checked = check_events(hooks);
    !checked.notes.is_empty() || !checked.unloadable.is_empty()
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum HookSeverity {
    Warning,
    Error,
    Fatal,
}

pub(crate) struct HookRecord {
    pub path: String,
    pub message: String,
    pub severity: HookSeverity,
    pub invalid_value: Option<String>,
}

pub(crate) fn settings_records(doc: &mut Map<String, Value>, events_listed: &[&str]) -> Vec<HookRecord> {
    let note = GUARD_NOTE;
    let Some(hooks) = doc.get("hooks").cloned() else { return Vec::new() };
    let record = |path: String, message: String, severity: HookSeverity, invalid: Option<String>| HookRecord { path, message, severity, invalid_value: invalid };
    if !hooks.is_object() {
        let received = parsed_type(Some(&hooks)).to_string();
        let nested = hooks.as_array().is_some_and(|items| items.iter().any(Value::is_object) || holds_guards(&hooks, 3, true, false, &[]) || deep_nulls(&hooks));
        if nested {
            return vec![record(
                "hooks".into(),
                format!("\"hooks\" must be an object mapping event names to matcher arrays; received {received} \u{2014} {note}."),
                HookSeverity::Error,
                Some(received),
            )];
        }
        doc.remove("hooks");
        return vec![record(
            "hooks".into(),
            format!("\"hooks\" must be an object mapping event names to matcher arrays; received {received}. This field was ignored."),
            HookSeverity::Warning,
            Some(received),
        )];
    }
    if is_single_matcher(&hooks) {
        return vec![record(
            "hooks".into(),
            format!("\"hooks\" must be an object mapping event names to matcher arrays; received a single matcher \u{2014} {note}."),
            HookSeverity::Error,
            None,
        )];
    }
    let mut out = Vec::new();
    let Some(map) = doc.get_mut("hooks").and_then(Value::as_object_mut) else { return out };
    let names: Vec<String> = map.keys().cloned().collect();
    for name in &names {
        let path = format!("hooks.{name}");
        let groups = map.get(name).cloned().unwrap_or(Value::Null);
        if !events_listed.contains(&name.as_str()) {
            if holds_guards(&groups, 3, !groups.is_array(), false, &[]) {
                out.push(record(
                    path,
                    format!("\"{name}\" is not a hook event, but it holds PreToolUse/PermissionRequest hooks \u{2014} {note}."),
                    HookSeverity::Error,
                    None,
                ));
                continue;
            }
            map.shift_remove(name);
            out.push(record(
                path,
                format!("Unknown hook event \"{name}\" was ignored. Valid events: {}", events_listed.join(", ")),
                HookSeverity::Warning,
                Some(name.clone()),
            ));
            continue;
        }
        if !groups.is_array() {
            let received = parsed_type(Some(&groups)).to_string();
            if (GUARDS.contains(&name.as_str()) && !groups.is_null()) || holds_guards(&groups, 3, false, false, &[]) {
                out.push(record(
                    path,
                    format!("Hook event \"{name}\" must be an array of matchers; received {received} \u{2014} {note}."),
                    HookSeverity::Error,
                    Some(received),
                ));
                continue;
            }
            map.shift_remove(name);
            out.push(record(
                path,
                format!("Hook event \"{name}\" must be an array of matchers; received {received}. This entry was ignored."),
                HookSeverity::Warning,
                Some(received),
            ));
        }
    }
    let remaining: Vec<String> = map.keys().cloned().collect();
    for name in remaining {
        let Some(groups) = map.get_mut(&name) else { continue };
        if !groups.is_array() {
            continue;
        }
        let (stripped, unloadable) = check_matchers(groups, GUARDS.contains(&name.as_str()));
        for (path, problem) in unloadable {
            out.push(record(format!("hooks.{name}.{path}"), format!("{problem} \u{2014} {note}."), HookSeverity::Fatal, None));
        }
        for (path, problem) in stripped {
            let what = if path.contains(".hooks.") { "entry" } else { "matcher" };
            out.push(record(format!("hooks.{name}.{path}"), format!("{problem}; {what} ignored."), HookSeverity::Warning, None));
        }
    }
    if !out.is_empty() && doc.get("hooks").and_then(Value::as_object).is_some_and(Map::is_empty) {
        doc.remove("hooks");
    }
    out
}

fn has_hooks(hooks: &Value) -> bool {
    hooks.as_object().is_some_and(|events| {
        EVENTS.iter().filter_map(|event| events.get(*event)?.as_array()).flatten()
            .any(|group| group.get("hooks").and_then(Value::as_array).is_some_and(|hooks| !hooks.is_empty()))
    })
}

pub fn registered(agent: &AgentDef, surface: Surface) -> Option<crate::config::Hooks> {
    let declared = agent.hooks.as_ref().filter(|hooks| has_hooks(hooks))?;
    if hooks_locked_to_plugins() && !matches!(agent.source, AgentSource::BuiltIn | AgentSource::Plugin) {
        return None;
    }
    if !definition_trusted(agent) {
        skip_untrusted(agent, surface, Withheld::Hooks);
        return None;
    }
    let mut hooks = crate::config::Hooks::default();
    let mut count = 0;
    for (event, groups) in declared.as_object()? {
        let Some(groups) = groups.as_array() else { continue };
        let renamed = surface == Surface::Subagent && event == "Stop";
        if renamed {
            log(&format!("Converting Stop hook to SubagentStop for agent '{}' (subagents trigger SubagentStop)", agent.agent_type));
        }
        let event = if renamed { "SubagentStop" } else { event.as_str() };
        let usable: Vec<Value> = groups.iter()
            .filter(|group| group.get("hooks").and_then(Value::as_array).is_some_and(|hooks| !hooks.is_empty()))
            .cloned()
            .collect();
        count += usable.iter().filter_map(|group| group.get("hooks")?.as_array()).map(Vec::len).sum::<usize>();
        let mut layer = Map::new();
        layer.insert(event.to_string(), Value::Array(usable));
        if let Ok(mut parsed) = serde_json::from_value::<crate::config::Hooks>(Value::Object(layer)) {
            for group in parsed.groups_mut(event).into_iter().flatten() {
                for hook in &mut group.hooks {
                    hook.from_agent = true;
                }
            }
            hooks.extend(parsed);
        }
    }
    if surface == Surface::Subagent && count > 0 {
        log(&format!("Registered {count} frontmatter hook(s) from agent '{}' for this agent's run", agent.agent_type));
    }
    Some(hooks)
}

pub(crate) fn hooks_locked_to_plugins() -> bool {
    crate::config::settings_sources().iter()
        .find(|(source, _)| source == "policySettings")
        .and_then(|(_, policy)| policy.get("strictPluginOnlyCustomization").cloned())
        .is_some_and(|value| match value {
            Value::Bool(on) => on,
            Value::Array(surfaces) => surfaces.iter().any(|surface| surface == "hooks"),
            _ => false,
        })
}

fn definition_folder(agent: &AgentDef) -> Option<std::path::PathBuf> {
    let path = agent.path.as_deref()?;
    let agents = path.ancestors().find(|dir| {
        dir.file_name().is_some_and(|name| name == "agents")
            && dir.parent().and_then(|parent| parent.file_name()).is_some_and(|name| name == ".claude")
    });
    match agents {
        Some(agents) => agents.parent()?.parent().map(std::path::Path::to_path_buf),
        None => path.parent().map(std::path::Path::to_path_buf),
    }
}

fn definition_trusted(agent: &AgentDef) -> bool {
    if agent.source != AgentSource::Project {
        return true;
    }
    let folder = definition_folder(agent).or_else(|| std::env::current_dir().ok());
    folder.is_some_and(|folder| {
        let key = crate::config::trust_key(&folder);
        crate::config::read_global_root()
            .get("projects").and_then(|projects| projects.get(&key))
            .and_then(|project| project.get("hasTrustDialogAccepted"))
            == Some(&Value::Bool(true))
    })
}

fn trust_advice(agent: &AgentDef) -> String {
    if crate::argv_fast::ignoring_persisted_trust() {
        return "No workspace trust record counts in this process, because CLAUDE_CODE_IGNORE_PERSISTED_TRUST is set or it was started with --ignore-persisted-trust (by a self-hosted runner under --trust-workspace false or for a session without the project setting source; by the VS Code extension, or a redirected `claude import`, for a folder you have not trusted, where a terminal would ask). Move the definition to the user or managed agents folder instead.".to_string();
    }
    match definition_folder(agent).or_else(|| std::env::current_dir().ok()) {
        Some(folder) => format!(
            "Run Claude Code in that folder once and accept the trust dialog, or set projects[{}].hasTrustDialogAccepted: true in {}.",
            escape_format_chars(&Value::String(crate::config::trust_key(&folder)).to_string()),
            crate::config::global_config_path().display(),
        ),
        None => "This session has no working directory and the definition has no folder of its own, so there is no folder to trust.".to_string(),
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Withheld {
    Hooks,
    McpServers,
    InitialPrompt,
    Definition,
}

impl Withheld {
    fn key(self) -> &'static str {
        match self {
            Withheld::Hooks => "hooks",
            Withheld::McpServers => "mcpServers",
            Withheld::InitialPrompt => "initialPrompt",
            Withheld::Definition => "definition",
        }
    }
}

pub(crate) fn skip_untrusted(agent: &AgentDef, surface: Surface, what: Withheld) {
    let surface_key = if surface == Surface::MainThread { "mainThread" } else { "subagent" };
    if matches!(what, Withheld::McpServers | Withheld::InitialPrompt) {
        static TOLD: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());
        let base_dir = agent.path.as_deref().and_then(std::path::Path::parent).map(|dir| dir.to_string_lossy().into_owned()).unwrap_or_default();
        let key = format!("agent-origin-skip\0{surface_key}\0{}\0{}\0{base_dir}", what.key(), agent.agent_type);
        let mut told = TOLD.lock().unwrap_or_else(|error| error.into_inner());
        if told.contains(&key) {
            return;
        }
        told.push(key);
    }
    let subject = if surface == Surface::MainThread { "main-thread agent" } else { "agent" };
    let name = spaced(&agent.agent_type);
    let skipped = match what {
        Withheld::Definition => format!("{subject} '{name}'"),
        Withheld::McpServers => format!("frontmatter MCP servers for {subject} '{name}'"),
        other => format!("frontmatter {} for {subject} '{name}'", other.key()),
    };
    log(&format!(
        "Skipping {skipped}: the folder its definition file came from is not trusted (source: {}). {}",
        agent.source.setting_name(), trust_advice(agent),
    ));
}

pub fn held_back(agent: &AgentDef) -> bool {
    if crate::config::growthbook_feature("tengu_curious_wand") == Some(Value::Bool(false)) {
        return false;
    }
    match definition_folder(agent).filter(|_| agent.source == AgentSource::Project) {
        Some(folder) => {
            if crate::config::persisted_project_trust(&folder)
                || (crate::env_registry::env_bool("CLAUDE_CODE_SANDBOXED") && session_trusted())
            {
                return false;
            }
        }
        None if definition_trusted(agent) => return false,
        None => {}
    }
    !crate::builtin_agents::print_mode()
        || std::env::current_dir().is_ok_and(|cwd| crate::config::persisted_project_trust(&cwd))
}

fn session_trusted() -> bool {
    std::env::current_dir().is_ok_and(|cwd| crate::config::project_trusted(&cwd))
}

pub fn trust_dialog_would_trust(agent: &AgentDef) -> bool {
    let Some(folder) = definition_folder(agent).filter(|_| agent.path.is_some()) else {
        return false;
    };
    let Ok(cwd) = std::env::current_dir() else {
        return false;
    };
    if crate::builtin_agents::print_mode()
        || crate::demo_mode::rke()
        || crate::runtime_env::var("CLAUDE_CODE_SESSION_KIND").as_deref() == Ok("bg")
        || crate::runtime_env::var_os("CLAUDE_BRIDGE_REATTACH_SESSION").is_some()
        || session_trusted()
        || !held_back(agent)
        || crate::argv_fast::ignoring_persisted_trust()
        || crate::platform::home_dir().is_some_and(|home| home == cwd)
    {
        return false;
    }
    crate::config::trust_would_cover(&crate::config::trust_key(&cwd), &folder)
}

pub fn held_back_at_launch(agent: &AgentDef) -> bool {
    held_back(agent) && !trust_dialog_would_trust(agent)
}

pub fn held_back_notice(file: &AgentDef, listed: Option<&AgentDef>, surface: Surface) -> String {
    let name = spaced(&file.agent_type);
    let folder = spaced(&definition_folder(file).map(|folder| folder.to_string_lossy().into_owned()).unwrap_or_default());
    let using = match listed {
        Some(listed) => format!("Using {} '{name}' agent", if listed.source == AgentSource::BuiltIn { "the built-in" } else { "another" }),
        None => format!("Running without the '{name}' agent"),
    };
    if !held_back(file) {
        return format!("{using} for this session. The agent file of that name in {folder} will be used from the next start.");
    }
    let what = if listed == Some(file) { Withheld::InitialPrompt } else { Withheld::Definition };
    skip_untrusted(file, surface, what);
    let lead = match what {
        Withheld::Definition => format!("{using}. The agent file of that name in {folder} was not used, because that folder is not trusted."),
        _ => format!("Started agent '{name}' without its initialPrompt, because its folder {folder} is not trusted."),
    };
    format!("{lead} If you trust this file: {}", trust_advice(file))
}

pub fn not_started_refusal(agent: &AgentDef) -> String {
    format!(
        "Agent '{}' was not started: its folder {} is not trusted, and another agent has a similar name. If you trust this file: {}",
        spaced(&agent.agent_type),
        spaced(&definition_folder(agent).map(|folder| folder.to_string_lossy().into_owned()).unwrap_or_default()),
        trust_advice(agent),
    )
}

pub fn inline_mcp_servers_held(agent: &AgentDef, surface: Surface) -> bool {
    let held = agent.mcp_servers.iter().any(|server| !server.is_string()) && !definition_trusted(agent);
    if held {
        skip_untrusted(agent, surface, Withheld::McpServers);
    }
    held
}

pub fn earlier_trust_refusal(agent: &AgentDef) -> Option<String> {
    let folder = definition_folder(agent)?;
    let hooks_off = crate::config::settings_sources().iter().any(|(source, settings)| {
        settings.get("disableAllHooks") == Some(&Value::Bool(true))
            || (source == "policySettings" && settings.get("allowManagedHooksOnly") == Some(&Value::Bool(true)))
    });
    let held = agent.source == AgentSource::Project
        && agent.hooks.as_ref().is_some_and(has_hooks)
        && !crate::env_registry::env_bool("CLAUDE_CODE_SANDBOXED")
        && !hooks_locked_to_plugins()
        && !hooks_off
        && crate::config::trust_asked_again(&folder);
    held.then(|| format!(
        "Agent '{}' was not run: its folder needs its own trust (a Yes given earlier doesn't count there), and without it the agent's hooks would be off. {}",
        spaced(&agent.agent_type), trust_advice(agent),
    ))
}

pub fn agent_setting(cwd: &std::path::Path) -> Option<String> {
    let sources = crate::config::settings_sources();
    let (source, agent) = sources.iter().rev().find_map(|(source, settings)| {
        settings.get("agent").and_then(Value::as_str).map(|agent| (source.as_str(), agent))
    })?;
    if !matches!(source, "projectSettings" | "localSettings") || !session_trusted() || !moved_settings_untrusted(cwd) {
        return Some(agent.to_string());
    }
    crate::skills::debug_log_line(&format!("Ignoring the agent setting from {source}: its folder is not trusted"));
    sources.iter()
        .find(|(source, _)| source == "userSettings")
        .and_then(|(_, settings)| settings.get("agent").and_then(Value::as_str))
        .map(str::to_string)
}

fn moved_settings_untrusted(cwd: &std::path::Path) -> bool {
    let Some(root) = crate::config::project_config_root() else { return false };
    let same = root == cwd || matches!((crate::platform::canonicalize(root), crate::platform::canonicalize(cwd)), (Ok(a), Ok(b)) if a == b);
    !same && !crate::config::persisted_project_trust(root)
}

struct Checked {
    notes: Vec<String>,
    unloadable: Vec<String>,
}

fn check_events(hooks: &mut Value) -> Checked {
    let mut checked = Checked { notes: Vec::new(), unloadable: Vec::new() };
    if is_single_matcher(hooks) || hooks.as_array().is_some_and(|items| items.iter().any(is_single_matcher)) {
        let received = if hooks.is_array() { "an array of matchers" } else { "a single matcher" };
        checked.unloadable.push(format!("hooks: must be an object mapping event names to matcher arrays; received {received}"));
        return checked;
    }
    let Some(events) = hooks.as_object_mut() else {
        return checked;
    };
    let mut dropped = Vec::new();
    for (event, groups) in events.iter_mut() {
        if !EVENTS.contains(&event.as_str()) {
            if holds_guards(groups, 3, !groups.is_array(), false, &[]) {
                checked.unloadable.push(format!("hooks.{event}: not a hook event, but it holds PreToolUse/PermissionRequest hooks"));
                continue;
            }
            dropped.push(event.clone());
            checked.notes.push(format!("hooks.{event}: unknown hook event; entry ignored"));
            continue;
        }
        if !groups.is_array() {
            let received = described_type(Some(groups));
            if (GUARDS.contains(&event.as_str()) && !groups.is_null()) || holds_guards(groups, 3, false, false, &[]) {
                checked.unloadable.push(format!("hooks.{event}: must be an array of matchers; received {received}"));
                continue;
            }
            dropped.push(event.clone());
            checked.notes.push(format!("hooks.{event}: must be an array of matchers; received {received}; entry ignored"));
            continue;
        }
        let (stripped, unloadable) = check_matchers(groups, GUARDS.contains(&event.as_str()));
        checked.notes.extend(stripped.into_iter().map(|(path, problem)| format!("hooks.{event}.{path}: {problem}; entry ignored")));
        checked.unloadable.extend(unloadable.into_iter().map(|(path, problem)| format!("hooks.{event}.{path}: {problem}")));
    }
    for event in dropped {
        events.shift_remove(&event);
    }
    checked
}

fn check_matchers(groups: &mut Value, guarding: bool) -> (Vec<(String, String)>, Vec<(String, String)>) {
    let Some(list) = groups.as_array_mut() else {
        return (Vec::new(), Vec::new());
    };
    let mut problems: Vec<(String, String)> = Vec::new();
    let mut hidden: Vec<(String, String)> = Vec::new();
    let mut index = list.len();
    while index > 0 {
        index -= 1;
        if holds_guards(&list[index], 3, false, false, &[]) {
            let entry = (index.to_string(), "holds PreToolUse/PermissionRequest hooks where a matcher was expected".to_string());
            if guarding { problems.push(entry) } else { hidden.push(entry) }
            continue;
        }
        let mut strip = |list: &mut Vec<Value>, problem: String| {
            if !guarding {
                list.remove(index);
            }
            problems.push((index.to_string(), problem));
        };
        let Some(group) = list[index].as_object() else {
            let problem = format!("Hook matcher must be an object; received {}", described_type(Some(&list[index])));
            strip(list, problem);
            continue;
        };
        if !group.get("hooks").is_some_and(Value::is_array) {
            let problem = format!("Hook matcher \"hooks\" must be an array of hook entries; received {}", described_type(group.get("hooks")));
            strip(list, problem);
            continue;
        }
        let mut entries = Vec::new();
        if let Some(hooks) = list[index].get_mut("hooks").and_then(Value::as_array_mut) {
            let mut at = hooks.len();
            while at > 0 {
                at -= 1;
                if let Some(problem) = hook_problem(&hooks[at]) {
                    if !guarding {
                        hooks.remove(at);
                    }
                    entries.push((format!("{index}.hooks.{at}"), problem));
                }
            }
        }
        let group = list[index].as_object().cloned().unwrap_or_default();
        if let Some(issue) = group_issues(&group, guarding).into_iter().next() {
            strip(list, format!("Invalid hook matcher ({})", issue.render()));
            continue;
        }
        problems.extend(entries);
    }
    problems.reverse();
    hidden.reverse();
    if guarding { (Vec::new(), problems) } else { (problems, hidden) }
}

struct Issue {
    path: String,
    message: String,
}

impl Issue {
    fn at(path: impl Into<String>, message: String) -> Self {
        Issue { path: path.into(), message }
    }

    fn render(&self) -> String {
        if self.path.is_empty() { self.message.clone() } else { format!("{}: {}", self.path, self.message) }
    }
}

fn group_issues(group: &Map<String, Value>, guarding: bool) -> Vec<Issue> {
    let mut issues = Vec::new();
    if let Some(matcher) = group.get("matcher").filter(|matcher| !matcher.is_string()) {
        issues.push(Issue::at("matcher", format!("Invalid input: expected string, received {}", parsed_type(Some(matcher)))));
    }
    if !guarding && !group.get("hooks").is_some_and(Value::is_array) {
        issues.push(Issue::at("hooks", format!("Invalid input: expected array, received {}", parsed_type(group.get("hooks")))));
    }
    issues
}

fn hook_problem(hook: &Value) -> Option<String> {
    let Some(entry) = hook.as_object() else {
        return Some(format!("Hook entry must be an object; received {}", described_type(Some(hook))));
    };
    let kind = match entry.get("type") {
        None => return Some("Hook entry has no \"type\"".to_string()),
        Some(Value::String(kind)) => kind.as_str(),
        Some(other) => return Some(format!("Hook entry \"type\" must be a string; received {}", described_type(Some(other)))),
    };
    if shape(kind).is_none() {
        return Some(format!("Unknown hook type \"{kind}\""));
    }
    let issues: Vec<String> = hook_entry_issues(hook).iter().map(Issue::render).collect();
    (!issues.is_empty()).then(|| format!("Invalid {kind} hook ({})", issues.join("; ")))
}

#[derive(Clone, Copy)]
enum Field {
    Text,
    NonEmptyText,
    Url,
    Positive,
    Flag,
    OneOf(&'static [&'static str]),
    TextList,
    TextMap,
    AnyMap,
    Lenient,
}

fn shape(kind: &str) -> Option<&'static [(&'static str, Field, bool)]> {
    const SHELLS: &[&str] = &["bash", "powershell"];
    const FAILURE: &[&str] = &["continue", "block"];
    Some(match kind {
        "command" => &[
            ("command", Field::Text, true), ("args", Field::TextList, false), ("if", Field::Text, false),
            ("shell", Field::OneOf(SHELLS), false), ("timeout", Field::Positive, false),
            ("onFailure", Field::OneOf(FAILURE), false), ("statusMessage", Field::Text, false),
            ("once", Field::Flag, false), ("async", Field::Flag, false), ("asyncRewake", Field::Flag, false),
            ("rewakeMessage", Field::NonEmptyText, false), ("rewakeSummary", Field::NonEmptyText, false),
            ("cloud", Field::Lenient, false),
        ],
        "prompt" => &[
            ("prompt", Field::Text, true), ("if", Field::Text, false), ("timeout", Field::Positive, false),
            ("model", Field::Text, false), ("continueOnBlock", Field::Flag, false),
            ("statusMessage", Field::Text, false), ("once", Field::Flag, false),
        ],
        "mcp_tool" => &[
            ("server", Field::Text, true), ("tool", Field::Text, true), ("input", Field::AnyMap, false),
            ("if", Field::Text, false), ("timeout", Field::Positive, false), ("statusMessage", Field::Text, false),
            ("once", Field::Flag, false),
        ],
        "http" => &[
            ("url", Field::Url, true), ("if", Field::Text, false), ("timeout", Field::Positive, false),
            ("onFailure", Field::OneOf(FAILURE), false), ("headers", Field::TextMap, false),
            ("allowedEnvVars", Field::TextList, false), ("statusMessage", Field::Text, false),
            ("once", Field::Flag, false), ("cloud", Field::Lenient, false),
        ],
        "agent" => &[
            ("prompt", Field::Text, true), ("if", Field::Text, false), ("timeout", Field::Positive, false),
            ("model", Field::Text, false), ("statusMessage", Field::Text, false), ("once", Field::Flag, false),
        ],
        _ => return None,
    })
}

fn hook_entry_issues(hook: &Value) -> Vec<Issue> {
    let Some(entry) = hook.as_object() else {
        return vec![Issue::at("", format!("Invalid input: expected object, received {}", parsed_type(Some(hook))))];
    };
    let Some(fields) = entry.get("type").and_then(Value::as_str).and_then(shape) else {
        return vec![Issue::at("", "Invalid input".to_string())];
    };
    let mut issues = Vec::new();
    for &(key, field, required) in fields {
        let Some(value) = entry.get(key) else {
            if required {
                issues.push(Issue::at(key, format!("Invalid input: expected {}, received undefined", expected(field))));
            }
            continue;
        };
        let wrong = |issues: &mut Vec<Issue>| issues.push(Issue::at(key, format!("Invalid input: expected {}, received {}", expected(field), parsed_type(Some(value)))));
        match field {
            Field::Text | Field::NonEmptyText | Field::Url => match value.as_str() {
                None => wrong(&mut issues),
                Some("") if matches!(field, Field::NonEmptyText) => issues.push(Issue::at(key, "Too small: expected string to have >=1 characters".to_string())),
                Some(text) if matches!(field, Field::Url) && reqwest::Url::parse(text).is_err() => issues.push(Issue::at(key, "Invalid URL".to_string())),
                Some(_) => {}
            },
            Field::Positive => match value.as_f64() {
                None => wrong(&mut issues),
                Some(number) if number <= 0.0 => issues.push(Issue::at(key, "Too small: expected number to be >0".to_string())),
                Some(_) => {}
            },
            Field::Flag => if !value.is_boolean() { wrong(&mut issues) },
            Field::OneOf(options) => if !value.as_str().is_some_and(|text| options.contains(&text)) {
                let listed: Vec<String> = options.iter().map(|option| format!("\"{option}\"")).collect();
                issues.push(Issue::at(key, format!("Invalid option: expected one of {}", listed.join("|"))));
            },
            Field::TextList => match value.as_array() {
                None => wrong(&mut issues),
                Some(items) => for (at, item) in items.iter().enumerate() {
                    if !item.is_string() {
                        issues.push(Issue::at(format!("{key}.{at}"), format!("Invalid input: expected string, received {}", parsed_type(Some(item)))));
                    }
                },
            },
            Field::TextMap => match value.as_object() {
                None => wrong(&mut issues),
                Some(map) => for (name, item) in map {
                    if !item.is_string() {
                        issues.push(Issue::at(format!("{key}.{name}"), format!("Invalid input: expected string, received {}", parsed_type(Some(item)))));
                    }
                },
            },
            Field::AnyMap => if !value.is_object() { wrong(&mut issues) },
            Field::Lenient => {}
        }
    }
    issues
}

fn expected(field: Field) -> &'static str {
    match field {
        Field::Text | Field::NonEmptyText | Field::Url | Field::OneOf(_) => "string",
        Field::Positive => "number",
        Field::Flag => "boolean",
        Field::TextList => "array",
        Field::TextMap | Field::AnyMap => "record",
        Field::Lenient => "unknown",
    }
}

pub(crate) fn top_level_guards(frontmatter: &Map<String, Value>) -> bool {
    let value = Value::Object(frontmatter.clone());
    guard_keys(&value)
        || frontmatter.iter().any(|(key, inner)| {
            key != "hooks" && !UNSCANNED.contains(&key.as_str())
                && holds_guards(inner, 3, !EVENTS.contains(&key.as_str()), false, &UNSCANNED)
        })
}

fn deep_nulls(value: &Value) -> bool {
    let mut stack: Vec<(&Value, u32)> = vec![(value, 1)];
    while let Some((node, depth)) = stack.pop() {
        let Value::Array(items) = node else { continue };
        for item in items {
            if item.is_array() {
                stack.push((item, depth + 1));
            } else if depth >= 32 && (item.is_null() || item.as_object().is_some_and(|map| map.values().any(Value::is_null))) {
                return true;
            }
        }
    }
    false
}

fn holds_guards(value: &Value, depth: u32, matchers_count: bool, in_hooks_list: bool, unscanned: &[&str]) -> bool {
    if guard_keys(value) || (matchers_count && is_single_matcher(value)) {
        return true;
    }
    if depth == 0 {
        return false;
    }
    match value {
        Value::Array(items) => items.iter().any(|item| holds_guards(item, depth - 1, matchers_count, in_hooks_list, unscanned)),
        Value::Object(map) => {
            if in_hooks_list && map.get("type").is_some_and(Value::is_string) {
                return false;
            }
            map.iter().any(|(key, inner)| {
                !unscanned.contains(&key.as_str())
                    && holds_guards(inner, depth - 1, matchers_count && !EVENTS.contains(&key.as_str()), key == "hooks" && inner.is_array(), unscanned)
            })
        }
        _ => false,
    }
}

fn described_type(value: Option<&Value>) -> &'static str {
    let Some(value) = value else { return "undefined" };
    match value {
        Value::Null => "null",
        Value::Array(_) => "an array",
        Value::String(_) => "a string",
        Value::Number(_) => "a number",
        Value::Bool(_) => "a boolean",
        Value::Object(_) => "an object",
    }
}

fn parsed_type(value: Option<&Value>) -> &'static str {
    match value {
        None => "undefined",
        Some(Value::Null) => "null",
        Some(Value::Bool(_)) => "boolean",
        Some(Value::Number(_)) => "number",
        Some(Value::String(_)) => "string",
        Some(Value::Array(_)) => "array",
        Some(Value::Object(_)) => "object",
    }
}

fn js_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(on) => *on,
        Value::Number(number) => number.as_f64().is_some_and(|number| number != 0.0),
        Value::String(text) => !text.is_empty(),
        _ => true,
    }
}

fn sanitize(text: &str) -> String {
    let spaced: String = text.chars().map(|c| if c.is_control() || is_format_char(c) { ' ' } else { c }).collect();
    spaced.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(200).collect()
}

fn spaced(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut in_run = false;
    for c in text.chars() {
        if c.is_control() || is_format_char(c) || c == '\u{2028}' || c == '\u{2029}' {
            if !in_run {
                out.push(' ');
            }
            in_run = true;
        } else {
            out.push(c);
            in_run = false;
        }
    }
    out
}

fn escape_format_chars(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if ('\u{7f}'..='\u{9f}').contains(&c) || c == '\u{2028}' || c == '\u{2029}' || is_format_char(c) {
            let mut units = [0u16; 2];
            for unit in c.encode_utf16(&mut units) {
                out.push_str(&format!("\\u{unit:04x}"));
            }
        } else {
            out.push(c);
        }
    }
    out
}

pub(crate) fn is_format_char(c: char) -> bool {
    matches!(c, '\u{ad}' | '\u{600}'..='\u{605}' | '\u{61c}' | '\u{6dd}' | '\u{70f}' | '\u{180e}'
        | '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2060}'..='\u{2064}' | '\u{2066}'..='\u{206f}'
        | '\u{feff}' | '\u{fff9}'..='\u{fffb}')
}

fn log(message: &str) {
    crate::skills::debug_log_line(message);
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn frontmatter(value: Value) -> Map<String, Value> {
        value.as_object().cloned().unwrap()
    }

    #[test]
    fn unknown_events_and_broken_entries_are_dropped() {
        let hooks = from_frontmatter(&frontmatter(json!({"hooks": {
            "Nope": [],
            "PostToolUse": [{"hooks": [{"type": "command", "command": "ok"}, {"type": "bogus"}]}],
        }})), "a").unwrap().unwrap();
        assert_eq!(hooks, json!({"PostToolUse": [{"hooks": [{"type": "command", "command": "ok"}]}]}));
    }

    #[test]
    fn a_broken_guard_makes_the_agent_unloadable() {
        assert!(from_frontmatter(&frontmatter(json!({"hooks": {"PreToolUse": [{"hooks": [{"type": "command"}]}]}})), "a").is_err());
        assert!(from_frontmatter(&frontmatter(json!({"PreToolUse": [{"hooks": []}]})), "a").is_err());
        assert!(from_frontmatter(&frontmatter(json!({"hooks": {"matcher": "x", "hooks": [{"type": "command", "command": "c"}]}})), "a").is_err());
        assert!(from_frontmatter(&frontmatter(json!({"hooks": "text"})), "a").is_err());
    }

    #[test]
    fn a_skill_with_a_broken_guard_loads_without_hooks_or_grants() {
        let skill = |value: Value| skill_from_frontmatter(&frontmatter(value), "guard", false);
        assert!(skill(json!({"PreToolUse": [{"hooks": []}]})).is_err());
        assert!(skill(json!({"hooks": {"PermissionRequest": [{"hooks": [{"type": "command"}]}]}})).is_err());
        assert_eq!(skill(json!({"name": "guard"})), Ok(None));
        assert_eq!(
            skill(json!({"hooks": {"Nope": [], "Stop": [{"hooks": [{"type": "command", "command": "ok"}]}]}})),
            Ok(Some(json!({"Stop": [{"hooks": [{"type": "command", "command": "ok"}]}]})))
        );
    }

    #[test]
    fn hook_problems_name_the_schema_issue() {
        assert_eq!(hook_problem(&json!({"type": "command", "timeout": 0})).unwrap(),
            "Invalid command hook (command: Invalid input: expected string, received undefined; timeout: Too small: expected number to be >0)");
        assert_eq!(hook_problem(&json!(3)).unwrap(), "Hook entry must be an object; received a number");
        assert_eq!(hook_problem(&json!({})).unwrap(), "Hook entry has no \"type\"");
    }
}
