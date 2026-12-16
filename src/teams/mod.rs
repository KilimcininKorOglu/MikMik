pub mod direct;
pub mod lead_key;
pub mod mailbox;
pub mod panes;
pub mod protocol;
pub mod runtime;
pub mod send;
pub mod spawn;
pub mod store;
pub mod teammate_process;
pub mod text;
#[cfg(test)]
mod e2e_tests;

use std::sync::Mutex;

pub const LEAD: &str = "team-lead";
pub const PALETTE: [&str; 8] = ["red", "blue", "green", "yellow", "purple", "orange", "pink", "cyan"];
pub const DEFAULT_MODE: &str = "in-process";

pub fn enabled() -> bool {
    let on = crate::env_registry::env_bool("CLAUDE_CODE_EXPERIMENTAL_AGENT_TEAMS")
        || crate::argv::args().any(|arg| arg == "--agent-teams");
    on && crate::config::growthbook_gate("tengu_amber_flint")
}

static MODE_OVERRIDE: Mutex<Option<String>> = Mutex::new(None);

pub fn set_mode_override(mode: &str) {
    *MODE_OVERRIDE.lock().unwrap_or_else(|error| error.into_inner()) = Some(mode.to_string());
}

pub fn mode_override() -> Option<String> {
    MODE_OVERRIDE.lock().unwrap_or_else(|error| error.into_inner()).clone()
}

pub fn clear_mode_override() {
    *MODE_OVERRIDE.lock().unwrap_or_else(|error| error.into_inner()) = None;
    *MODE_SNAPSHOT.lock().unwrap_or_else(|error| error.into_inner()) = None;
}

static MODE_SNAPSHOT: Mutex<Option<String>> = Mutex::new(None);

pub fn capture_mode() {
    let captured = mode_override().unwrap_or_else(|| {
        crate::config::merged_setting("teammateMode")
            .and_then(|value| value.as_str().map(str::to_string))
            .filter(|mode| matches!(mode.as_str(), "auto" | "tmux" | "iterm2" | "in-process"))
            .unwrap_or_else(|| DEFAULT_MODE.to_string())
    });
    crate::skills::debug_log_line(&format!("[TeammateModeSnapshot] Captured: {captured}"));
    *MODE_SNAPSHOT.lock().unwrap_or_else(|error| error.into_inner()) = Some(captured);
}

pub fn mode() -> String {
    if let Some(mode) = MODE_SNAPSHOT.lock().unwrap_or_else(|error| error.into_inner()).clone() {
        return mode;
    }
    capture_mode();
    MODE_SNAPSHOT.lock().unwrap_or_else(|error| error.into_inner()).clone().unwrap_or_else(|| DEFAULT_MODE.to_string())
}

#[derive(Clone, Debug)]
pub struct Member {
    pub name: String,
    pub agent_id: String,
    pub color: Option<String>,
    pub task_id: Option<String>,
    pub description: String,
}

struct State {
    team: String,
    lead_id: String,
    members: Vec<Member>,
    colors: std::collections::HashMap<String, &'static str>,
}

static STATE: Mutex<Option<State>> = Mutex::new(None);

fn state<R>(f: impl FnOnce(&mut Option<State>) -> R) -> R {
    f(&mut STATE.lock().unwrap_or_else(|error| error.into_inner()))
}

pub fn session_team_name(session_id: &str) -> String {
    let id: String = session_id.chars().take(8).collect::<String>().to_ascii_lowercase();
    format!("session-{id}")
}

pub fn current_team() -> Option<String> {
    state(|state| state.as_ref().map(|state| state.team.clone()))
        .or_else(|| teammate_process::identity().map(|identity| identity.team.clone()))
}

pub fn lead_id() -> Option<String> {
    state(|state| state.as_ref().map(|state| state.lead_id.clone()))
}

fn shutdown_prompt(input_open: bool, active: bool, sent: &mut bool) -> Option<&'static str> {
    if input_open || !active || std::mem::replace(sent, true) {
        return None;
    }
    Some("<system-reminder>
You are running in non-interactive mode and cannot return a response to the user until your team is shut down.

You MUST shut down your team before preparing your final response:
1. Use requestShutdown to ask each team member to shut down gracefully
2. Wait for shutdown approvals
3. Use the cleanup operation to clean up the team
4. Only then provide your final response to the user

The user cannot receive your response until the team is completely shut down.
</system-reminder>

Shut down your team and prepare your final response for the user.")
}

pub(crate) fn print_shutdown_prompt(input_open: bool, sent: &mut bool) -> Option<&'static str> {
    let active = state(|state| state.as_ref().is_some_and(|team| !team.members.is_empty()));
    shutdown_prompt(input_open, active, sent)
}

#[test]
fn team_shutdown_waits_for_input_close_and_fires_once() {
    let mut sent = false;
    assert_eq!(shutdown_prompt(true, true, &mut sent), None);
    assert_eq!(shutdown_prompt(false, false, &mut sent), None);
    assert_eq!(shutdown_prompt(false, true, &mut sent), Some("<system-reminder>\nYou are running in non-interactive mode and cannot return a response to the user until your team is shut down.\n\nYou MUST shut down your team before preparing your final response:\n1. Use requestShutdown to ask each team member to shut down gracefully\n2. Wait for shutdown approvals\n3. Use the cleanup operation to clean up the team\n4. Only then provide your final response to the user\n\nThe user cannot receive your response until the team is completely shut down.\n</system-reminder>\n\nShut down your team and prepare your final response for the user."));
    assert_eq!(shutdown_prompt(false, true, &mut sent), None);
}

pub fn members() -> Vec<Member> {
    state(|state| state.as_ref().map(|state| state.members.clone()).unwrap_or_default())
}

pub fn member_by_name(name: &str) -> Option<Member> {
    members().into_iter().find(|member| member.name == name)
}

pub fn member_by_task(task_id: &str) -> Option<Member> {
    members().into_iter().find(|member| member.task_id.as_deref() == Some(task_id))
}

fn assign_color(agent_id: &str) -> Option<&'static str> {
    state(|state| {
        let colors = &mut state.as_mut()?.colors;
        if let Some(&color) = colors.get(agent_id) {
            return Some(color);
        }
        let color = PALETTE[(1 + colors.len()) % PALETTE.len()];
        colors.insert(agent_id.to_owned(), color);
        Some(color)
    })
}

pub fn lead_color() -> &'static str {
    PALETTE[0]
}

pub(crate) fn add_member(member: Member) {
    state(|state| {
        if let Some(state) = state {
            state.members.retain(|existing| existing.agent_id != member.agent_id);
            state.members.push(member);
        }
    })
}

pub(crate) fn remove_member(name: &str) -> Option<Member> {
    state(|state| {
        let state = state.as_mut()?;
        let at = state.members.iter().position(|member| member.name == name)?;
        Some(state.members.remove(at))
    })
}

pub fn init_session(session_id: &str, cwd: &std::path::Path) {
    capture_mode();
    let team = session_team_name(session_id);
    let lead_id = format!("{LEAD}@{team}");
    store::create_team(&team, &lead_id, session_id, cwd);
    let tasks = crate::config::config_dir().join("tasks");
    let (from, to) = (tasks.join(store::sanitize(session_id)), tasks.join(store::sanitize(&team)));
    if team != session_id && from.is_dir() && !to.exists() {
        let _ = std::fs::rename(from, &to);
    }
    let _ = std::fs::create_dir_all(&to);
    state(|state| {
        *state = Some(State { team, lead_id, members: Vec::new(), colors: Default::default() });
    });
}

pub fn teammate_of(rt: &crate::tools::Runtime) -> Option<Member> {
    rt.agent_task_id().and_then(member_by_task)
}

pub fn sender_name(rt: &crate::tools::Runtime) -> String {
    teammate_of(rt)
        .map(|member| member.name)
        .or_else(|| teammate_process::identity().map(|identity| identity.name.clone()))
        .unwrap_or_else(|| LEAD.to_string())
}

pub fn sender_color(rt: &crate::tools::Runtime) -> Option<String> {
    match teammate_of(rt) {
        Some(member) => member.color,
        None => teammate_process::identity().and_then(|identity| identity.color.clone()),
    }
}

pub fn now_iso() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

pub fn now_ms() -> u64 {
    chrono::Utc::now().timestamp_millis() as u64
}

pub fn task_list_id() -> Option<String> {
    current_team()
}

pub fn extend_agent_schema(schema: &mut serde_json::Value) {
    use serde_json::json;
    let Some(properties) = schema.get_mut("properties").and_then(serde_json::Value::as_object_mut) else { return };
    if properties.contains_key("name") {
        return;
    }
    properties.insert("mode".into(), json!({
        "description": "Deprecated; ignored. Subagents inherit the parent session's permission mode; agent-definition frontmatter may override it.",
        "enum": ["acceptEdits", "auto", "bypassPermissions", "default", "dontAsk", "plan"],
        "type": "string",
    }));
    properties.insert("name".into(), json!({
        "description": "Name for the spawned agent. Makes it addressable via SendMessage({to: name}) while running.",
        "pattern": "^[A-Za-z0-9][A-Za-z0-9_-]{0,63}$",
        "type": "string",
    }));
    properties.insert("team_name".into(), json!({
        "description": "Deprecated; ignored. The session has a single implicit team.",
        "type": "string",
    }));
    let mut entries: Vec<(String, serde_json::Value)> = std::mem::take(properties).into_iter().collect();
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    properties.extend(entries);
}

static AGENT_NAMES: Mutex<Vec<(String, String)>> = Mutex::new(Vec::new());

pub fn register_agent_name(name: &str, task_id: &str) {
    let mut names = AGENT_NAMES.lock().unwrap_or_else(|error| error.into_inner());
    names.retain(|(existing, _)| !existing.eq_ignore_ascii_case(name));
    names.push((name.to_string(), task_id.to_string()));
}

pub fn agent_named(name: &str) -> Option<String> {
    let names = AGENT_NAMES.lock().unwrap_or_else(|error| error.into_inner());
    names.iter().find(|(existing, _)| existing.eq_ignore_ascii_case(name)).map(|(_, id)| id.clone())
}

pub fn name_of_agent(task_id: &str) -> Option<String> {
    let names = AGENT_NAMES.lock().unwrap_or_else(|error| error.into_inner());
    names.iter().rev().find(|(_, id)| id == task_id).map(|(name, _)| name.clone())
}

pub fn allocate_agent_name(base: &str, live: impl Fn(&str) -> bool) -> String {
    let mut stem = String::with_capacity(base.len());
    let mut in_run = false;
    for c in base.chars() {
        if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
            stem.push(c);
            in_run = false;
        } else if !in_run {
            stem.push('-');
            in_run = true;
        }
    }
    let stem: String = stem.trim_start_matches('-').chars().take(64).collect();
    let stem = if stem.is_empty() { "agent".to_string() } else { stem };
    let teammates: Vec<String> = members().into_iter().map(|member| member.name).collect();
    (1..)
        .map(|n| if n == 1 { stem.clone() } else { format!("{stem}-{n}") })
        .find(|name| {
            !spawn::reserved_name(name)
                && !teammates.contains(name)
                && agent_named(name).is_none_or(|task_id| !live(&task_id))
        })
        .unwrap_or(stem)
}

#[cfg(test)]
mod allocate_name_tests {
    #[test]
    fn names_are_cut_and_move_past_live_holders() {
        assert_eq!(super::allocate_agent_name("--plugin:Review PR!", |_| false), "plugin-Review-PR-");
        assert_eq!(super::allocate_agent_name("???", |_| false), "agent");
        assert_eq!(super::allocate_agent_name("main", |_| false), "main-2");
        super::register_agent_name("alloc-test-skill", "a-live");
        assert_eq!(super::allocate_agent_name("alloc-test-skill", |id| id == "a-live"), "alloc-test-skill-2");
        assert_eq!(super::allocate_agent_name("alloc-test-skill", |_| false), "alloc-test-skill");
    }
}
